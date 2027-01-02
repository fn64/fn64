//! Presentation-only True Widescreen 3D (`16:9 Wide` / `21:9 Ultra`) geometry
//! capture, projection classification, widened frustum clipping, and host
//! replay lowering for the HLE 3D presentation path.
//!
//! Strict presentation-only invariants:
//! - Zero cost when [`PresentationWidescreenMode::Classic`] is active (no
//!   recorder is constructed and the 4:3 path is 100% bit-identical).
//! - Never modifies guest RDRAM, guest CPU/RSP state, `RdpState`, TMEM, save
//!   states, or `SimulationStateDigest`.
//! - Widens ONLY genuine 3D perspective projection matrices (`m[3][2] != 0`
//!   and `m[3][3] == 0` in column-vector form, or perspective `P * V` whose
//!   projective row has non-zero XYZ components); orthographic/2D matrices,
//!   `TextureRectangle`s, and partial `FillRectangle`s stay centered and
//!   aspect-preserved inside the 4:3 safe region without horizontal stretching.
//! - Pure 2D / orthographic scenes and LLE / raw-RDP-only scenes produce no
//!   widened 3D pass and fall back gracefully to pillarboxed 4:3.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use fn64_render::{NeutralTriangleVertex, RectViewportPixels, TriangleSource};
use fn64_render_ir::{Mat4 as IrMat4, PhysicalRange};

use crate::combiner::{AlphaInput, AlphaInputSlot, ColorInput, ColorInputSlot, CombineParams};
use crate::post_process::PresentationFrameShape;
use crate::production::presentation_geometry::host_draw::{
    append_packed_fill, append_solid_rect, append_triangle_draw,
};
use crate::production::presentation_geometry::replay::{DrawTiles, Rect};
use crate::raw_dpc::{
    decode_triangle_vertices, texture_rectangle_vertices, RawTextureRectangle, RawTriangle,
    RetrievedTriangleDraw,
};
use crate::state::{Color4, CycleType, FillColor, OtherMode, PrimColor, PrimDepth, RdpState};
use crate::targets::rdp_raster::ZBufferKey;
use crate::targets::{
    resolve_fill_pixel_rectangle, ColorTargetFormat, ColorTargetKey, HostReplay, PrimitiveClip,
    RasterVertex, RdpScissorRect, TriangleTargetExtent,
};
use crate::tmem::{
    project_tmem, HlePhysicalTmemShadow, TileBindingParams, TileIndex, TmemGpuProjection,
};
use crate::{CombinerConstantRegisters, FillRectangle, PresentationSpriteFilter};

use super::gbi::FogFactor;
use super::provenance::{HleDrawTiles, HleReplayRect};

/// Bounded cap on captured widescreen GBI source triangles per display list so
/// pathological tasks fail closed to 4:3 rather than growing host memory
/// without bound.
pub(crate) const MAX_WIDESCREEN_TRIANGLES: usize = 32_768;

/// Bounded cap on accumulated replay ops per color target across multi-task
/// frames (e.g. 3D scene task followed by 2D HUD task).
pub(crate) const MAX_WIDESCREEN_OPS: usize = 49_152;

/// Presentation-only widescreen 3D aspect policy for the HLE host HD 3D
/// presentation path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PresentationWidescreenMode {
    /// Standard N64 4:3 framing (100% bit-identical to baseline).
    #[default]
    Classic = 0,
    /// True 16:9 widescreen 3D frustum extension (`K = 4/3` horizontal width).
    Wide16x9 = 1,
    /// True 21:9 ultrawide 3D frustum extension (`K = 7/4` horizontal width).
    Ultra21x9 = 2,
}

impl PresentationWidescreenMode {
    pub const ALL: [Self; 3] = [Self::Classic, Self::Wide16x9, Self::Ultra21x9];

    pub(crate) const fn from_code(code: u64) -> Self {
        match code {
            1 => Self::Wide16x9,
            2 => Self::Ultra21x9,
            _ => Self::Classic,
        }
    }

    pub const fn is_widened(self) -> bool {
        !matches!(self, Self::Classic)
    }

    /// Exact rational horizontal width expansion `(num, den)` relative to
    /// native 4:3: `4:3 -> (1, 1)`, `16:9 -> (4, 3)`, `21:9 -> (7, 4)`.
    pub const fn horizontal_expansion_ratio(self) -> (u32, u32) {
        match self {
            Self::Classic => (1, 1),
            Self::Wide16x9 => (4, 3),
            Self::Ultra21x9 => (7, 4),
        }
    }

    /// Symmetric per-side logical pixel padding and total expanded logical
    /// width `(pad_left, wide_width)` for a native 4:3 width `base_width`.
    ///
    /// Examples:
    /// - `320` at `Classic`: `(0, 320)`
    /// - `320` at `Wide16x9`: `(53, 426)`
    /// - `320` at `Ultra21x9`: `(120, 560)` (`560 / 240 = 21/9` exact)
    /// - `480` at `Wide16x9`: `(80, 640)` (`640 / 480 = 4/3` exact)
    /// - `480` at `Ultra21x9`: `(180, 840)` (`840 / 480 = 7/4` exact)
    pub const fn expanded_width(self, base_width: u32) -> (u32, u32) {
        let (num, den) = self.horizontal_expansion_ratio();
        if num <= den {
            return (0, base_width);
        }
        let extra = (num - den) as u64;
        let pad = ((base_width as u64 * extra + den as u64) / (2 * den as u64)) as u32;
        (pad, base_width.saturating_add(pad.saturating_mul(2)))
    }

    pub const fn frame_shape(self) -> PresentationFrameShape {
        match self {
            Self::Classic => PresentationFrameShape::Original,
            Self::Wide16x9 => PresentationFrameShape::Widescreen,
            Self::Ultra21x9 => PresentationFrameShape::Ultrawide,
        }
    }

    /// Infer which widescreen mode produced a delivered `PresentationGeometry`
    /// of width `geometry_width` for a native VI field of width `native_width`
    /// at density `scale`. Returns [`Self::Classic`] when not widened.
    pub const fn infer_from_geometry_width(
        native_width: u32,
        scale: u32,
        geometry_width: u32,
    ) -> Self {
        if scale == 0 || native_width == 0 {
            return Self::Classic;
        }
        let wide16 = Self::Wide16x9.expanded_width(native_width).1;
        if wide16.saturating_mul(scale) == geometry_width {
            return Self::Wide16x9;
        }
        let ultra21 = Self::Ultra21x9.expanded_width(native_width).1;
        if ultra21.saturating_mul(scale) == geometry_width {
            return Self::Ultra21x9;
        }
        Self::Classic
    }
}

/// Logical expanded canvas layout for one guest color target and active
/// [`PresentationWidescreenMode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WidescreenCanvasLayout {
    pub mode: PresentationWidescreenMode,
    pub guest_width: u32,
    pub guest_height: u32,
    pub pad_left: u32,
    pub wide_width: u32,
}

impl WidescreenCanvasLayout {
    pub const fn new(
        mode: PresentationWidescreenMode,
        guest_width: u32,
        guest_height: u32,
    ) -> Self {
        let (pad_left, wide_width) = mode.expanded_width(guest_width);
        Self {
            mode,
            guest_width,
            guest_height,
            pad_left,
            wide_width,
        }
    }

    pub const fn wide_extent(self) -> TriangleTargetExtent {
        TriangleTargetExtent {
            width: self.wide_width,
            height: self.guest_height,
        }
    }

    /// Horizontal clip-space expansion ratio (`wide_width / guest_width`),
    /// always `>= 1.0`. Clipping perspective triangles against
    /// `[-K * w, +K * w]` fills `[0, wide_width)` cleanly with zero horizontal
    /// stretching when projected with `screen_x = pad_left + vp.tx + ndc_x * vp.sx`.
    pub fn horizontal_clip_limit(self) -> f32 {
        if self.guest_width == 0 {
            1.0
        } else {
            self.wide_width as f32 / self.guest_width as f32
        }
    }
}

/// Classification of the active GBI projection matrix for widescreen gating.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WidescreenProjectionClass {
    /// Genuine 3D perspective projection (`w_clip` depends on eye-space Z).
    Perspective,
    /// Orthographic, identity, 2D overlay, or degenerate projection — MUST NOT
    /// be horizontally widened.
    OrthographicOr2d,
}

/// Classify an N64 row-vector projection matrix (`clip = v_row * M * P`,
/// where column 3 computes `clip.w = x*m[0][3] + y*m[1][3] + z*m[2][3] + m[3][3]`).
///
/// Recognizes:
/// 1. Standard pure N64 perspective projection (`m[2][3] != 0 && m[3][3] == 0`,
///    equivalently column-vector `m[3][2] != 0 && m[3][3] == 0`), and
/// 2. Combined `V * P` on the projection stack (`guPerspective` followed by
///    `guLookAt` multiplied onto `G_MTX_PROJECTION`), where column 3's XYZ
///    vector equals `-camera_forward` (`m[0][3]^2 + m[1][3]^2 + m[2][3]^2 > 0`).
///
/// Rejects identity, `guOrtho`/`guOrthoF`, `V * O` (column 3 is `[0, 0, 0, 1]`),
/// scaled affine matrices (`[0, 0, 0, s]`), and non-finite or degenerate matrices
/// as [`WidescreenProjectionClass::OrthographicOr2d`].
pub fn classify_row_vector_projection(m: [[f32; 4]; 4]) -> WidescreenProjectionClass {
    if !m.iter().flatten().all(|v| v.is_finite()) {
        return WidescreenProjectionClass::OrthographicOr2d;
    }
    // Upper 3x2 must map X and Y non-degenerately into clip X and clip Y.
    let col0_sq = m[0][0] * m[0][0] + m[1][0] * m[1][0] + m[2][0] * m[2][0];
    let col1_sq = m[0][1] * m[0][1] + m[1][1] * m[1][1] + m[2][1] * m[2][1];
    if col0_sq <= 1e-10 || col1_sq <= 1e-10 {
        return WidescreenProjectionClass::OrthographicOr2d;
    }
    // Column 3 in row-vector layout equals bottom row 3 in column-vector layout.
    let w_x = m[0][3];
    let w_y = m[1][3];
    let w_z = m[2][3];
    let w_w = m[3][3];
    let proj_xyz_sq = w_x * w_x + w_y * w_y + w_z * w_z;

    // Pure perspective signature (`m_col[3][2] != 0 && m_col[3][3] == 0`).
    if w_z.abs() > 1e-6 && w_w.abs() <= 1e-5 && w_x.abs() <= 1e-5 && w_y.abs() <= 1e-5 {
        return WidescreenProjectionClass::Perspective;
    }
    // Combined `V * P` on the projection stack: projective W depends on
    // rotated eye Z, so the XYZ length of column 3 is strictly non-zero
    // (whereas every orthographic or affine `V * O` has `w_x = w_y = w_z = 0`).
    if proj_xyz_sq > 1e-6 {
        return WidescreenProjectionClass::Perspective;
    }
    WidescreenProjectionClass::OrthographicOr2d
}

/// Classify a transposed column-vector projection matrix (`clip = P * v_col`,
/// where `p.rows[3]` computes `clip.w`).
pub fn classify_column_vector_projection(p: IrMat4) -> WidescreenProjectionClass {
    let row_vec = [
        [p.rows[0].x, p.rows[1].x, p.rows[2].x, p.rows[3].x],
        [p.rows[0].y, p.rows[1].y, p.rows[2].y, p.rows[3].y],
        [p.rows[0].z, p.rows[1].z, p.rows[2].z, p.rows[3].z],
        [p.rows[0].w, p.rows[1].w, p.rows[2].w, p.rows[3].w],
    ];
    classify_row_vector_projection(row_vec)
}

/// Active GBI viewport parameters captured at `emit_triangle`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WidescreenViewport {
    pub sx: f32,
    pub sy: f32,
    pub sz: f32,
    pub tx: f32,
    pub ty: f32,
    pub tz: f32,
}

impl WidescreenViewport {
    /// True when this viewport spans essentially the full guest 4:3 width
    /// (including horizontal split-screen viewports, which are full-width and
    /// half-height, while excluding inset minimaps and vertical split-screen
    /// halves so adjacent viewports never bleed into each other).
    pub(crate) fn is_full_width(self, guest_width: u32) -> bool {
        if guest_width == 0 {
            return false;
        }
        let gw = guest_width as f32;
        let full_w = 2.0 * self.sx.abs();
        let center_err = (self.tx - gw * 0.5).abs();
        full_w >= gw * 0.85 && center_err <= (gw * 0.08).max(4.0)
    }
}

/// Post-MVP, post-lighting unclipped vertex captured at `gbi.rs::emit_triangle`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WidescreenSourceVertex {
    pub clip: [f32; 4],
    pub s_texel_q5: f32,
    pub t_texel_q5: f32,
    pub rgba: [f32; 4],
}

/// One unclipped GBI triangle captured in program order at its exact
/// `[rdp_word_start, rdp_word_end)` position in `LoweredDisplayList::rdp_words`.
///
/// When a triangle was trivially rejected by guest 4:3 `gSPClipRatio` (e.g. a
/// 3D triangle sitting entirely in the 16:9 / 21:9 extended left or right
/// wing), `rdp_word_start == rdp_word_end`, allowing the batch joiner to still
/// bind the exact live RDP combiner, texture, tile, scissor, and depth state
/// at that point in the display list.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WidescreenGbiTriangle {
    pub rdp_word_start: usize,
    pub rdp_word_end: usize,
    pub verts: [WidescreenSourceVertex; 3],
    pub flat_rgba: Option<[f32; 4]>,
    pub viewport: WidescreenViewport,
    pub projection_class: WidescreenProjectionClass,
    pub fog: FogFactor,
    pub fog_enabled: bool,
    pub cull_front: bool,
    pub cull_back: bool,
    pub shaded: bool,
    pub textured: bool,
    pub texture_perspective: bool,
    pub tile: u8,
    pub max_level: u8,
    pub texture_scale: [f32; 2],
}

/// Presentation-only recorder passed into pure GBI lowering ONLY when
/// `widescreen_mode.is_widened()`. Zero overhead when `None`.
#[derive(Default, Debug)]
pub(crate) struct HleWidescreenRecorder {
    triangles: Vec<WidescreenGbiTriangle>,
    cap_hit: bool,
}

impl HleWidescreenRecorder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record_triangle(&mut self, tri: WidescreenGbiTriangle) {
        if self.cap_hit {
            return;
        }
        if self.triangles.len() >= MAX_WIDESCREEN_TRIANGLES {
            self.cap_hit = true;
            return;
        }
        self.triangles.push(tri);
    }

    pub(crate) fn finish(self) -> LoweredWidescreenGeometry {
        LoweredWidescreenGeometry {
            triangles: self.triangles,
            cap_hit: self.cap_hit,
        }
    }
}

/// Output of [`HleWidescreenRecorder`] carried on `LoweredDisplayList`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LoweredWidescreenGeometry {
    pub triangles: Vec<WidescreenGbiTriangle>,
    pub cap_hit: bool,
}

/// Maximum horizontal TV-overscan margin (in native guest pixels) treated as
/// full-width for clears, fades, letterbox bars, and skyboxes. Matches
/// [`expand_scissor_for_widescreen`]'s 64 quarter-pixel (16 px) edge margin
/// and `replay.rs`'s `MAX_DEPTH_BORDER_MARGIN`.
const OVERSCAN_MARGIN_X: u32 = 16;

/// Maximum vertical TV-overscan margin (in native guest pixels) treated as
/// full-viewport for overscan-inset Z/color clears and full-screen fades.
/// Strictly below 25% of 240p so split-screen halves never match.
const OVERSCAN_MARGIN_Y: u32 = 24;

/// One immutable host-replay operation in a committed widescreen HLE pass.
#[derive(Clone, Debug)]
pub(crate) enum WidescreenReplayOp {
    ColorFill {
        rect: HleReplayRect,
        rgba: [u8; 4],
        is_full_clear: bool,
    },
    PackedColorFill {
        rect: HleReplayRect,
        even_rgba16: u16,
        odd_rgba16: u16,
    },
    DepthFill {
        rect: HleReplayRect,
        depth_norm: f32,
        is_full_clear: bool,
    },
    ShadedFillRect {
        draws: [RetrievedTriangleDraw; 2],
        rect: HleReplayRect,
        tmem: Arc<TmemGpuProjection>,
        tiles: Option<HleDrawTiles>,
    },
    Perspective3dTriangle {
        tri: WidescreenGbiTriangle,
        other_mode: OtherMode,
        combine_params: CombineParams,
        tile_binding: TileBindingParams,
        blend_color: Color4,
        env_color: Color4,
        prim_color: PrimColor,
        fog_color: Color4,
        scissor: RdpScissorRect,
        prim_depth: Option<PrimDepth>,
        combiner_constants: CombinerConstantRegisters,
        tmem: Arc<TmemGpuProjection>,
        tiles: Option<HleDrawTiles>,
    },
    /// Unclipped orthographic/2D GBI triangle preserved in exact source floats
    /// so tiled 2D skyboxes and HUD quads share bit-identical vertex seams
    /// instead of fixed-point Q16.16 guest-clipped slope quantization.
    OrthoGbiTriangle {
        tri: WidescreenGbiTriangle,
        other_mode: OtherMode,
        combine_params: CombineParams,
        tile_binding: TileBindingParams,
        blend_color: Color4,
        env_color: Color4,
        prim_color: PrimColor,
        fog_color: Color4,
        scissor: RdpScissorRect,
        prim_depth: Option<PrimDepth>,
        combiner_constants: CombinerConstantRegisters,
        tmem: Arc<TmemGpuProjection>,
        tiles: Option<HleDrawTiles>,
    },
    Non3dDraw {
        retrieved: RetrievedTriangleDraw,
        tmem: Arc<TmemGpuProjection>,
        tiles: Option<HleDrawTiles>,
    },
}

/// Complete immutable HLE replay pass for one color target used by the
/// presentation geometry worker when `Wide16x9` or `Ultra21x9` is active.
#[derive(Clone, Debug)]
pub(crate) struct WidescreenReplayPass {
    pub clear_rgba: Option<[u8; 4]>,
    pub ops: Vec<WidescreenReplayOp>,
    pub has_perspective_3d: bool,
    pub complete: bool,
}

/// Pending pass staged on `CommittedHleExecution` and published atomically
/// ONLY after the entire HLE commit succeeds.
#[derive(Clone, Debug)]
pub(crate) struct PendingWidescreenPass {
    pub target_key: ColorTargetKey,
    /// Actually written physical byte span of `target_key` (clamped to active
    /// drawn rows >= configured VI height). Prevents a target whose
    /// `TargetRows` history was inflated by an earlier multi-buffer clear from
    /// evicting adjacent double/triple-buffered framebuffers in
    /// [`HleWidescreenStore`].
    pub active_range: PhysicalRange,
    pub touched_ranges: Vec<PhysicalRange>,
    pub replay_pass: WidescreenReplayPass,
}

/// Committed pass stored per color target in `CommittedGeometry`.
#[derive(Clone, Debug)]
pub(crate) struct CommittedWidescreenPass {
    pub write_generation: u64,
    pub target_key: ColorTargetKey,
    pub active_range: PhysicalRange,
    pub touched_ranges: Vec<PhysicalRange>,
    pub committed_target_bytes: Arc<Vec<u8>>,
    pub replay_pass: Arc<WidescreenReplayPass>,
    /// Set once `HleWidescreenStore::committed_pass_for_origin` serves this
    /// pass to VI presentation. Any subsequent non-clearing task targeting the
    /// same framebuffer must invalidate/replace rather than appending across
    /// frames.
    presented: Arc<AtomicBool>,
}

/// Per-target committed widescreen pass store owned by `CommittedGeometry`.
///
/// Supports multi-task frames (e.g., Task 1 clears & draws 3D world; Task 2
/// draws 2D HUD overlays on the same framebuffer without clearing) and
/// invalidates cleanly on any overlapping color-target write or fallback.
#[derive(Default)]
pub(crate) struct HleWidescreenStore {
    passes: HashMap<ColorTargetKey, CommittedWidescreenPass>,
    next_generation: u64,
}

impl HleWidescreenStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn clear(&mut self) {
        self.passes.clear();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.passes.is_empty()
    }

    /// Evict committed widescreen passes whose active color-target range
    /// overlaps `range`. Deliberately ignores shared Z-buffers in
    /// `touched_ranges` so Frame N+1's Z-buffer writes never evict Frame N's
    /// double/triple-buffered color pass while VI is scanning it out.
    pub(crate) fn invalidate_overlapping_range(&mut self, range: PhysicalRange) {
        self.passes
            .retain(|_, pass| !crate::targets::physical_ranges_overlap(pass.active_range, range));
    }

    pub(crate) fn can_append_overlay(&self, pending: &PendingWidescreenPass) -> bool {
        if pending.replay_pass.clear_rgba.is_some() || !pending.replay_pass.complete {
            return false;
        }
        self.passes.get(&pending.target_key).is_some_and(|existing| {
            !existing.presented.load(Ordering::Acquire)
                && existing.replay_pass.complete
                && existing.replay_pass.has_perspective_3d
                && existing
                    .replay_pass
                    .ops
                    .len()
                    .saturating_add(pending.replay_pass.ops.len())
                    <= MAX_WIDESCREEN_OPS
        })
    }

    pub(crate) fn publish_committed(
        &mut self,
        pending: PendingWidescreenPass,
        committed_target_bytes: Arc<Vec<u8>>,
    ) {
        let key = pending.target_key;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;

        // If this task did not perform a full clear and an existing unpresented
        // complete 3D pass is already resident for this exact target, append
        // this task's ops (e.g., a same-frame second display-list task drawing
        // 2D HUD overlays). Once `committed_pass_for_origin` has served the
        // pass to VI, never append across frames so a subsequent pure-2D frame
        // drops the stale 3D scene instead of retaining it in the side wings.
        if self.can_append_overlay(&pending) {
            let union_range = {
                let existing = self
                    .passes
                    .get(&key)
                    .expect("can_append_overlay verified resident target entry");
                let union_start = existing
                    .active_range
                    .start()
                    .get()
                    .min(pending.active_range.start().get());
                let union_end = existing
                    .active_range
                    .end()
                    .max(pending.active_range.end());
                key.address()
                    .layout()
                    .range(union_start, union_end)
                    .unwrap_or(existing.active_range)
            };
            // Evict any OTHER resident pass whose active range overlaps the
            // extended union height so an adjacent framebuffer overwritten by
            // the overlay cannot stay resident and win VI lookup.
            self.passes.retain(|other_key, pass| {
                *other_key == key
                    || !crate::targets::physical_ranges_overlap(pass.active_range, union_range)
            });
            let existing = self
                .passes
                .get_mut(&key)
                .expect("can_append_overlay verified resident target entry");
            let mut merged = (*existing.replay_pass).clone();
            merged.ops.extend(pending.replay_pass.ops);
            merged.has_perspective_3d |= pending.replay_pass.has_perspective_3d;
            existing.replay_pass = Arc::new(merged);
            existing.committed_target_bytes = committed_target_bytes;
            existing.write_generation = generation;
            existing.active_range = union_range;
            for r in pending.touched_ranges {
                if !existing.touched_ranges.contains(&r) {
                    existing.touched_ranges.push(r);
                }
            }
            return;
        }

        // Remove any prior pass overlapping this color target's active byte
        // span (without evicting disjoint sibling framebuffers when TargetRows
        // remembers a larger historical clear height).
        self.invalidate_overlapping_range(pending.active_range);

        // Only retain passes that actually contain genuine 3D perspective
        // geometry; a pure 2D/orthographic task (or an already-presented 3D
        // target overwritten by pure 2D) replaces any stale 3D pass with
        // absence so presentation falls back cleanly to pillarboxed 4:3.
        if pending.replay_pass.has_perspective_3d && pending.replay_pass.complete {
            self.passes.insert(
                key,
                CommittedWidescreenPass {
                    write_generation: generation,
                    target_key: key,
                    active_range: pending.active_range,
                    touched_ranges: pending.touched_ranges,
                    committed_target_bytes,
                    replay_pass: Arc::new(pending.replay_pass),
                    presented: Arc::new(AtomicBool::new(false)),
                },
            );
        }
    }

    pub(crate) fn committed_pass_for_origin(
        &self,
        vi_origin: u32,
        row_step_ok: impl Fn(ColorTargetKey) -> bool,
    ) -> Option<&CommittedWidescreenPass> {
        let pass = self
            .passes
            .values()
            .filter(|pass| {
                pass.replay_pass.has_perspective_3d
                    && pass.replay_pass.complete
                    && pass.active_range.start().get() <= vi_origin
                    && vi_origin < pass.active_range.end()
                    && row_step_ok(pass.target_key)
            })
            .max_by_key(|pass| pass.target_key.address().get())?;
        pass.presented.store(true, Ordering::Release);
        Some(pass)
    }
}

/// Joins [`LoweredWidescreenGeometry`] with live RDP state during Phase 1 of
/// `hle/execute.rs::build_hle_rdp_batches`, strictly read-only with respect to
/// guest execution.
pub(crate) struct WidescreenBatchJoiner<'a> {
    lowered: &'a LoweredWidescreenGeometry,
    configured_height: u32,
    record_touched_ranges: bool,
    next_tri: usize,
    primary_target: Option<ColorTargetKey>,
    primary_z_addr: Option<u32>,
    cleared_z_targets: HashMap<u32, (u16, HleReplayRect)>,
    /// Value: `(clear_rgba, rect, is_exact_full_target)`.
    cleared_color_targets: HashMap<u32, ([u8; 4], HleReplayRect, bool)>,
    pre3d_ops_by_target: HashMap<u32, Vec<WidescreenReplayOp>>,
    max_written_y_by_target: HashMap<u32, u32>,
    single_non3d_target: Option<ColorTargetKey>,
    multiple_non3d_targets: bool,
    clear_rgba: Option<[u8; 4]>,
    ops: Vec<WidescreenReplayOp>,
    touched_ranges: Vec<PhysicalRange>,
    has_perspective_3d: bool,
    complete: bool,
    cached_tmem: Option<Arc<TmemGpuProjection>>,
    cached_tile_table: Option<[TileBindingParams; 8]>,
    zero_tmem: Arc<TmemGpuProjection>,
}

impl<'a> WidescreenBatchJoiner<'a> {
    pub(crate) fn new(
        lowered: &'a LoweredWidescreenGeometry,
        configured_height: u32,
        record_touched_ranges: bool,
    ) -> Self {
        Self {
            lowered,
            configured_height,
            record_touched_ranges,
            next_tri: 0,
            primary_target: None,
            primary_z_addr: None,
            cleared_z_targets: HashMap::new(),
            cleared_color_targets: HashMap::new(),
            pre3d_ops_by_target: HashMap::new(),
            max_written_y_by_target: HashMap::new(),
            single_non3d_target: None,
            multiple_non3d_targets: false,
            clear_rgba: None,
            ops: Vec::with_capacity(lowered.triangles.len().min(MAX_WIDESCREEN_OPS)),
            touched_ranges: Vec::new(),
            has_perspective_3d: false,
            complete: !lowered.cap_hit,
            cached_tmem: None,
            cached_tile_table: None,
            zero_tmem: Arc::new(TmemGpuProjection {
                bytes: [0; fn64_render_ir::TMEM_BYTES as usize],
                validity_words: [0; crate::tmem::TMEM_VALIDITY_WORDS],
            }),
        }
    }

    fn active_height(&self, key: ColorTargetKey) -> u32 {
        let key_h = key.extent().height();
        if self.configured_height == 0 {
            key_h
        } else {
            self.configured_height.min(key_h)
        }
    }

    fn note_written_y(&mut self, addr: u32, y1: u32) {
        let entry = self.max_written_y_by_target.entry(addr).or_insert(0);
        *entry = (*entry).max(y1);
    }

    fn compute_active_range(&self, key: ColorTargetKey) -> PhysicalRange {
        let key_h = key.extent().height();
        let max_y = self
            .max_written_y_by_target
            .get(&key.address().get())
            .copied()
            .unwrap_or(0);
        let floor_h = if self.configured_height == 0 {
            key_h
        } else {
            self.configured_height.min(key_h)
        };
        let active_rows = max_y.max(floor_h).min(key_h).max(1);
        let row_bytes =
            u64::from(key.extent().width()).saturating_mul(u64::from(key.format().bytes_per_pixel()));
        let active_end = u64::from(key.address().get())
            .saturating_add(u64::from(active_rows).saturating_mul(row_bytes))
            .min(u64::from(key.range().end())) as u32;
        key.address()
            .layout()
            .range(key.address().get(), active_end)
            .unwrap_or_else(|_| key.range())
    }

    pub(crate) fn invalidate_tmem_cache(&mut self) {
        self.cached_tmem = None;
    }

    pub(crate) fn invalidate_tiles_cache(&mut self) {
        self.cached_tile_table = None;
    }

    fn current_tiles(&mut self, state: &RdpState, base: u8, max_level: u8) -> HleDrawTiles {
        let table = *self
            .cached_tile_table
            .get_or_insert_with(|| snapshot_tile_table(state));
        HleDrawTiles {
            table,
            base,
            max_level,
        }
    }

    fn current_tmem(&mut self, tmem_shadow: &HlePhysicalTmemShadow) -> Arc<TmemGpuProjection> {
        if let Some(tmem) = &self.cached_tmem {
            return Arc::clone(tmem);
        }
        let proj = Arc::new(project_tmem(tmem_shadow));
        self.cached_tmem = Some(Arc::clone(&proj));
        proj
    }

    fn record_touched_range(&mut self, range: PhysicalRange) {
        if self.record_touched_ranges && !self.touched_ranges.contains(&range) {
            self.touched_ranges.push(range);
        }
    }

    fn note_non3d_target(&mut self, key: ColorTargetKey) {
        match self.single_non3d_target {
            None => self.single_non3d_target = Some(key),
            Some(prev) if prev != key => self.multiple_non3d_targets = true,
            _ => {}
        }
    }

    fn push_op(&mut self, op: WidescreenReplayOp) {
        if !self.complete {
            return;
        }
        if self.ops.len() >= MAX_WIDESCREEN_OPS {
            self.complete = false;
            return;
        }
        self.ops.push(op);
    }

    /// Lock `primary_target` on the first genuine 3D perspective triangle,
    /// materializing its deferred Z clear, Color clear, and any pre-3D ops
    /// targeted at the same buffer in exact program order.
    fn lock_primary_target(&mut self, key: ColorTargetKey, cmd_z_key: Option<ZBufferKey>) {
        if self.primary_target.is_some() {
            return;
        }
        self.primary_target = Some(key);
        self.record_touched_range(key.range());
        if let Some(zk) = cmd_z_key {
            self.primary_z_addr = Some(zk.address().get());
            if let Some(&(clear_val, z_rect)) = self.cleared_z_targets.get(&zk.address().get()) {
                let depth_norm = decode_z_clear_norm(clear_val);
                self.push_op(WidescreenReplayOp::DepthFill {
                    rect: z_rect,
                    depth_norm,
                    is_full_clear: true,
                });
            }
        }
        if let Some(&(rgba, c_rect, is_exact_full)) =
            self.cleared_color_targets.get(&key.address().get())
        {
            if is_exact_full {
                self.clear_rgba = Some(rgba);
                self.push_op(WidescreenReplayOp::ColorFill {
                    rect: c_rect,
                    rgba,
                    is_full_clear: true,
                });
            } else {
                // Overscan-inset full-viewport clear: seed the canvas with
                // opaque black so TV overscan borders stay cleanly black
                // (never seeded with stale 4:3 framebuffer pixels via
                // `expand_widescreen_seed`), then let the widened `ColorFill`
                // or pre-3D `ShadedFillRect` paint the active viewport across
                // the full 16:9 / 21:9 width.
                self.clear_rgba = Some([0, 0, 0, 255]);
                if rgba != [0, 0, 0, 0] {
                    self.push_op(WidescreenReplayOp::ColorFill {
                        rect: c_rect,
                        rgba,
                        is_full_clear: false,
                    });
                }
            }
        }
        if let Some(pre_ops) = self.pre3d_ops_by_target.remove(&key.address().get()) {
            for op in pre_ops {
                self.push_op(op);
            }
        }
    }

    /// Flush any GBI triangles whose `rdp_word_start <= word_idx` and that
    /// emitted ZERO guest RDP words (`rdp_word_start == rdp_word_end`, e.g.
    /// triangles sitting entirely in the 16:9 / 21:9 extended side wings that
    /// guest 4:3 `gSPClipRatio` trivially rejected!).
    pub(crate) fn flush_zero_word_triangles_at(
        &mut self,
        word_idx: usize,
        current_key: Option<ColorTargetKey>,
        working_state: &RdpState,
        working_tmem: &HlePhysicalTmemShadow,
        current_scissor: Option<RdpScissorRect>,
    ) {
        while self.next_tri < self.lowered.triangles.len() {
            let tri = &self.lowered.triangles[self.next_tri];
            if tri.rdp_word_start > word_idx {
                break;
            }
            if tri.rdp_word_start < word_idx {
                if tri.rdp_word_end > word_idx {
                    // Triangle is still in progress (e.g. 2nd+ clipped fan piece);
                    // `on_raw_triangle` owns consuming the remaining pieces.
                    break;
                }
                // Already completely passed.
                self.next_tri += 1;
                continue;
            }
            if tri.rdp_word_end > tri.rdp_word_start {
                // Emitted guest RDP words: will be consumed by `on_raw_triangle`.
                break;
            }
            // Zero-word triangle at exact `word_idx`: bind live RDP state now!
            let tri_clone = tri.clone();
            self.next_tri += 1;
            if tri_clone.projection_class != WidescreenProjectionClass::Perspective {
                continue;
            }
            let Some(key) = current_key else {
                continue;
            };
            let mode = working_state.other_mode();
            let wants_depth = mode.depth_compare_enabled() || mode.depth_update_enabled();
            let cmd_z_key = if wants_depth {
                working_state
                    .z_image()
                    .and_then(|z| ZBufferKey::try_new(z.address(), key.extent()).ok())
            } else {
                None
            };
            let scissor = current_scissor.unwrap_or_else(|| full_target_scissor(key));
            self.emit_perspective_triangle(
                tri_clone,
                key,
                cmd_z_key,
                working_state,
                working_tmem,
                scissor,
            );
        }
    }

    fn emit_perspective_triangle(
        &mut self,
        tri: WidescreenGbiTriangle,
        key: ColorTargetKey,
        cmd_z_key: Option<ZBufferKey>,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: RdpScissorRect,
    ) {
        self.lock_primary_target(key, cmd_z_key);
        if self.primary_target != Some(key) {
            return;
        }
        if let Some(zk) = cmd_z_key {
            if let Some(z_end) = zk.address().get().checked_add(zk.byte_len()) {
                if let Ok(zr) = zk.address().layout().range(zk.address().get(), z_end) {
                    self.record_touched_range(zr);
                }
            }
        }
        self.has_perspective_3d = true;
        self.note_written_y(
            key.address().get(),
            u32::from(scissor.lower_right_y()).div_ceil(4),
        );
        let tiles = self.current_tiles(state, tri.tile, tri.max_level);
        // Always match `tile_binding` to `tiles.table[tile & 7]` whenever
        // `tiles: Some(tiles)` is supplied: on N64 RDP hardware, `gSPTexture`
        // disable does not detach `TEXEL0` from `CombineParams`, so passing
        // `TileBindingParams::unbound()` alongside a bound `tiles` table makes
        // `host_draw` set `TEXEL0` and triggers `TMEM_SAMPLE_STATUS_NO_TILE_BINDING`.
        let tile_binding = tiles.table[usize::from(tri.tile & 7)];
        let tmem = self.current_tmem(tmem_shadow);
        let combiner_constants = CombinerConstantRegisters {
            convert: state.convert(),
            key_r: state.key_r(),
            key_gb: state.key_gb(),
        };
        self.push_op(WidescreenReplayOp::Perspective3dTriangle {
            tri,
            other_mode: state.other_mode(),
            combine_params: state.combine(),
            tile_binding,
            blend_color: state.blend_color(),
            env_color: state.env_color(),
            prim_color: state.prim_color(),
            fog_color: state.fog_color(),
            scissor,
            prim_depth: state.prim_depth(),
            combiner_constants,
            tmem,
            tiles: Some(tiles),
        });
    }

    fn emit_ortho_gbi_triangle(
        &mut self,
        tri: WidescreenGbiTriangle,
        key: ColorTargetKey,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: RdpScissorRect,
    ) {
        if project_ortho_gbi_screen_pts(&tri).is_none() {
            return;
        }
        let tiles = self.current_tiles(state, tri.tile, tri.max_level);
        let tile_binding = tiles.table[usize::from(tri.tile & 7)];
        let tmem = self.current_tmem(tmem_shadow);
        let combiner_constants = CombinerConstantRegisters {
            convert: state.convert(),
            key_r: state.key_r(),
            key_gb: state.key_gb(),
        };
        let sc_y1 = u32::from(scissor.lower_right_y()).div_ceil(4);
        let op = WidescreenReplayOp::OrthoGbiTriangle {
            tri,
            other_mode: state.other_mode(),
            combine_params: state.combine(),
            tile_binding,
            blend_color: state.blend_color(),
            env_color: state.env_color(),
            prim_color: state.prim_color(),
            fog_color: state.fog_color(),
            scissor,
            prim_depth: state.prim_depth(),
            combiner_constants,
            tmem,
            tiles: Some(tiles),
        };
        if self.primary_target.is_none() {
            self.note_non3d_target(key);
            self.note_written_y(key.address().get(), sc_y1);
            let list = self
                .pre3d_ops_by_target
                .entry(key.address().get())
                .or_default();
            if list.len() < MAX_WIDESCREEN_OPS {
                list.push(op);
            }
        } else if self.primary_target == Some(key) {
            self.note_written_y(key.address().get(), sc_y1);
            self.push_op(op);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_fill_rect(
        &mut self,
        key: ColorTargetKey,
        mode: OtherMode,
        fill_color: Option<FillColor>,
        fill: FillRectangle,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: RdpScissorRect,
        was_skipped_empty: bool,
    ) {
        self.record_touched_range(key.range());
        if was_skipped_empty {
            return;
        }
        let whole = HleReplayRect {
            x0: 0,
            y0: 0,
            x1: key.extent().width(),
            y1: key.extent().height(),
        };
        let addr = key.address().get();
        let active_h = self.active_height(key);

        if matches!(mode.cycle_type(), CycleType::OneCycle | CycleType::TwoCycle) {
            // Outside CycleType::Fill, RDP FillRectangle lower-right bounds are
            // exclusive and pixels flow through the combiner and blender
            // (matching `replay.rs` StepKind::Shaded).
            if (mode.depth_compare_enabled() || mode.depth_update_enabled())
                && !mode.primitive_depth_source()
            {
                self.complete = false;
                return;
            }
            let left = i32::from(fill.upper_left_x()) >> 2;
            let top = i32::from(fill.upper_left_y()) >> 2;
            let right = i32::from(fill.lower_right_x()) >> 2;
            let bottom = i32::from(fill.lower_right_y()) >> 2;
            if left >= right || top >= bottom {
                return;
            }
            let sc_x0 = scissor.first_column();
            let sc_y0 = u32::from(scissor.upper_left_y()).div_ceil(4);
            let sc_x1 = scissor.column_limit().min(whole.x1);
            let sc_y1 = u32::from(scissor.lower_right_y())
                .div_ceil(4)
                .min(whole.y1);
            let rect = HleReplayRect {
                x0: (left.max(0) as u32).max(sc_x0),
                y0: (top.max(0) as u32).max(sc_y0),
                x1: (right.max(0) as u32).min(sc_x1),
                y1: (bottom.max(0) as u32).min(sc_y1),
            };
            if rect.is_empty() {
                return;
            }
            let combine = state.combine();
            let two_cycle = mode.cycle_type() == CycleType::TwoCycle;
            let reads_texels = combine_reads_texels(combine, two_cycle);
            let (tiles, tile_binding, tmem) = if reads_texels {
                let tiles = self.current_tiles(state, 0, 0);
                let tile_binding = tiles.table[0];
                (Some(tiles), tile_binding, self.current_tmem(tmem_shadow))
            } else {
                (None, TileBindingParams::unbound(), Arc::clone(&self.zero_tmem))
            };
            let combiner_constants = CombinerConstantRegisters {
                convert: state.convert(),
                key_r: state.key_r(),
                key_gb: state.key_gb(),
            };
            let viewport = RectViewportPixels {
                left,
                top,
                right,
                bottom,
            };
            let draws = unit_rect_vertices().map(|vertices| RetrievedTriangleDraw {
                vertices,
                source: TriangleSource::TextureRectangle,
                viewport: Some(viewport),
                other_mode: mode,
                combine_params: combine,
                tile_binding,
                blend_color: state.blend_color(),
                env_color: state.env_color(),
                prim_color: state.prim_color(),
                fog_color: state.fog_color(),
                scissor: Some(scissor),
                prim_depth: state.prim_depth(),
                combiner_constants,
            });
            let op = WidescreenReplayOp::ShadedFillRect {
                draws,
                rect,
                tmem,
                tiles,
            };
            let is_overscan_full =
                rect_covers_viewport_with_overscan(rect, key.extent().width(), active_h);
            if self.primary_target.is_none() {
                self.note_non3d_target(key);
                self.note_written_y(addr, rect.y1);
                if !mode.force_blend()
                    && !reads_texels
                    && is_overscan_full
                    && self
                        .pre3d_ops_by_target
                        .get(&addr)
                        .is_none_or(Vec::is_empty)
                {
                    // Sentinel `[0, 0, 0, 0]` requests an opaque black canvas
                    // seed without emitting a duplicate solid `ColorFill`,
                    // letting this `ShadedFillRect` paint the real combiner color.
                    self.cleared_color_targets
                        .entry(addr)
                        .or_insert(([0, 0, 0, 0], rect, false));
                }
                let list = self.pre3d_ops_by_target.entry(addr).or_default();
                if list.len() < MAX_WIDESCREEN_OPS {
                    list.push(op);
                }
            } else if self.primary_target == Some(key) {
                self.note_written_y(addr, rect.y1);
                self.push_op(op);
            }
            return;
        }

        if mode.cycle_type() != CycleType::Fill {
            return;
        }
        let Some(fill_color) = fill_color else {
            return;
        };
        let Some(rect) = resolve_fill_rect(fill, scissor, whole) else {
            return;
        };
        let is_exact_full = rect.covers_extent(key.extent().width(), key.extent().height());
        let is_overscan_full =
            rect_covers_viewport_with_overscan(rect, key.extent().width(), active_h);

        if is_overscan_full && key.format() == ColorTargetFormat::Rgba16 {
            let hi = (fill_color.value() >> 16) as u16;
            let lo = fill_color.value() as u16;
            if hi == lo {
                self.cleared_z_targets.insert(addr, (hi, rect));
            }
        }

        if let Some(rgba) = uniform_fill_rgba(key.format(), fill_color) {
            if self.primary_target.is_none() {
                self.note_written_y(addr, rect.y1);
                if is_exact_full {
                    self.cleared_color_targets.insert(addr, (rgba, rect, true));
                    self.pre3d_ops_by_target.remove(&addr);
                } else if is_overscan_full {
                    self.cleared_color_targets.insert(addr, (rgba, rect, false));
                    self.pre3d_ops_by_target.remove(&addr);
                } else {
                    self.note_non3d_target(key);
                    let list = self.pre3d_ops_by_target.entry(addr).or_default();
                    if list.len() < MAX_WIDESCREEN_OPS {
                        list.push(WidescreenReplayOp::ColorFill {
                            rect,
                            rgba,
                            is_full_clear: false,
                        });
                    }
                }
                return;
            }

            if self.primary_target == Some(key) {
                self.note_written_y(addr, rect.y1);
                self.push_op(WidescreenReplayOp::ColorFill {
                    rect,
                    rgba,
                    is_full_clear: is_exact_full,
                });
            } else if self.primary_z_addr == Some(addr)
                && is_overscan_full
                && key.format() == ColorTargetFormat::Rgba16
            {
                let hi = (fill_color.value() >> 16) as u16;
                self.push_op(WidescreenReplayOp::DepthFill {
                    rect,
                    depth_norm: decode_z_clear_norm(hi),
                    is_full_clear: true,
                });
            }
            return;
        }

        // Packed even/odd RGBA16 FillColor (`hi != lo`).
        if key.format() == ColorTargetFormat::Rgba16 {
            let even_rgba16 = (fill_color.value() >> 16) as u16;
            let odd_rgba16 = fill_color.value() as u16;
            let op = WidescreenReplayOp::PackedColorFill {
                rect,
                even_rgba16,
                odd_rgba16,
            };
            if self.primary_target.is_none() {
                self.note_non3d_target(key);
                self.note_written_y(addr, rect.y1);
                if is_overscan_full {
                    self.cleared_color_targets
                        .insert(addr, ([0, 0, 0, 0], rect, false));
                    self.pre3d_ops_by_target.remove(&addr);
                }
                let list = self.pre3d_ops_by_target.entry(addr).or_default();
                if list.len() < MAX_WIDESCREEN_OPS {
                    list.push(op);
                }
            } else if self.primary_target == Some(key) {
                self.note_written_y(addr, rect.y1);
                self.push_op(op);
            }
        }
    }

    /// Fast-path consumption of a captured GBI triangle (`Perspective` or exact
    /// `OrthographicOr2d`) without needing a decoded `RawTriangle`. Returns
    /// `true` when this word range was fully handled (including subsequent fan
    /// pieces of an already-emitted GBI triangle).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_consume_gbi_triangle(
        &mut self,
        cmd_start: usize,
        cmd_end: usize,
        key: ColorTargetKey,
        cmd_z_key: Option<ZBufferKey>,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: RdpScissorRect,
    ) -> bool {
        self.record_touched_range(key.range());

        while self.next_tri < self.lowered.triangles.len()
            && self.lowered.triangles[self.next_tri].rdp_word_end <= cmd_start
        {
            self.next_tri += 1;
        }
        let Some(gbi_tri) = self.lowered.triangles.get(self.next_tri) else {
            return false;
        };
        if !(gbi_tri.rdp_word_start <= cmd_start && cmd_end <= gbi_tri.rdp_word_end) {
            return false;
        }
        if gbi_tri.projection_class == WidescreenProjectionClass::Perspective {
            if cmd_start == gbi_tri.rdp_word_start {
                let tri_clone = gbi_tri.clone();
                self.emit_perspective_triangle(
                    tri_clone,
                    key,
                    cmd_z_key,
                    state,
                    tmem_shadow,
                    scissor,
                );
            }
            if cmd_end == gbi_tri.rdp_word_end {
                self.next_tri += 1;
            }
            return true;
        }
        if can_emit_exact_ortho_gbi(gbi_tri) {
            if cmd_start == gbi_tri.rdp_word_start {
                let tri_clone = gbi_tri.clone();
                self.emit_ortho_gbi_triangle(tri_clone, key, state, tmem_shadow, scissor);
            }
            if cmd_end == gbi_tri.rdp_word_end {
                self.next_tri += 1;
            }
            return true;
        }
        if cmd_end == gbi_tri.rdp_word_end {
            self.next_tri += 1;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_raw_triangle(
        &mut self,
        cmd_start: usize,
        cmd_end: usize,
        key: ColorTargetKey,
        cmd_z_key: Option<ZBufferKey>,
        triangle: &RawTriangle,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: RdpScissorRect,
        was_skipped_empty: bool,
    ) {
        if self.try_consume_gbi_triangle(
            cmd_start,
            cmd_end,
            key,
            cmd_z_key,
            state,
            tmem_shadow,
            scissor,
        ) {
            return;
        }
        self.on_fallback_raw_triangle(triangle, key, state, tmem_shadow, scissor, was_skipped_empty);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_fallback_raw_triangle(
        &mut self,
        triangle: &RawTriangle,
        key: ColorTargetKey,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: RdpScissorRect,
        was_skipped_empty: bool,
    ) {
        if was_skipped_empty {
            return;
        }
        let (retrieved, tmem, tiles) =
            self.build_retrieved_raw_triangle(triangle, state, tmem_shadow, Some(scissor));
        let sc_y1 = u32::from(scissor.lower_right_y()).div_ceil(4);
        let op = WidescreenReplayOp::Non3dDraw {
            retrieved,
            tmem,
            tiles,
        };
        if self.primary_target.is_none() {
            self.note_non3d_target(key);
            self.note_written_y(key.address().get(), sc_y1);
            let list = self
                .pre3d_ops_by_target
                .entry(key.address().get())
                .or_default();
            if list.len() < MAX_WIDESCREEN_OPS {
                list.push(op);
            }
        } else if self.primary_target == Some(key) {
            self.note_written_y(key.address().get(), sc_y1);
            self.push_op(op);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_texrect(
        &mut self,
        key: ColorTargetKey,
        raw_rect: &RawTextureRectangle,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: RdpScissorRect,
        was_skipped_empty: bool,
    ) {
        self.record_touched_range(key.range());
        if was_skipped_empty {
            return;
        }
        let mode = state.other_mode();
        let Some(verts) = texture_rectangle_vertices(*raw_rect, mode.cycle_type()) else {
            return;
        };
        let tmem = self.current_tmem(tmem_shadow);
        let tiles = self.current_tiles(state, raw_rect.tile(), 0);
        let tile_binding = tiles.table[usize::from(raw_rect.tile() & 7)];
        let combiner_constants = CombinerConstantRegisters {
            convert: state.convert(),
            key_r: state.key_r(),
            key_gb: state.key_gb(),
        };
        let mk_vert = |idx: usize| {
            let v = verts.vertex(idx);
            let pos = v.position();
            NeutralTriangleVertex {
                x: pos[0],
                y: pos[1],
                z: 0.0,
                w: 1.0,
                texcoord: v.texcoord(),
                color: [1.0; 4],
            }
        };
        let tris = [
            [mk_vert(0), mk_vert(1), mk_vert(2)],
            [mk_vert(3), mk_vert(4), mk_vert(5)],
        ];
        for vertices in tris {
            let retrieved = RetrievedTriangleDraw {
                vertices,
                source: TriangleSource::TextureRectangle,
                viewport: Some(RectViewportPixels {
                    left: verts.viewport.left,
                    top: verts.viewport.top,
                    right: verts.viewport.right,
                    bottom: verts.viewport.bottom,
                }),
                other_mode: mode,
                combine_params: state.combine(),
                tile_binding,
                blend_color: state.blend_color(),
                env_color: state.env_color(),
                prim_color: state.prim_color(),
                fog_color: state.fog_color(),
                scissor: Some(scissor),
                prim_depth: state.prim_depth(),
                combiner_constants,
            };
            let rect_y1 = (verts.viewport.bottom.max(0) as u32)
                .min(u32::from(scissor.lower_right_y()).div_ceil(4));
            let op = WidescreenReplayOp::Non3dDraw {
                retrieved,
                tmem: Arc::clone(&tmem),
                tiles: Some(tiles),
            };
            if self.primary_target.is_none() {
                self.note_non3d_target(key);
                self.note_written_y(key.address().get(), rect_y1);
                let list = self
                    .pre3d_ops_by_target
                    .entry(key.address().get())
                    .or_default();
                if list.len() < MAX_WIDESCREEN_OPS {
                    list.push(op);
                }
            } else if self.primary_target == Some(key) {
                self.note_written_y(key.address().get(), rect_y1);
                self.push_op(op);
            }
        }
    }

    fn build_retrieved_raw_triangle(
        &mut self,
        triangle: &RawTriangle,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: Option<RdpScissorRect>,
    ) -> (
        RetrievedTriangleDraw,
        Arc<TmemGpuProjection>,
        Option<HleDrawTiles>,
    ) {
        let mode = state.other_mode();
        let tv = decode_triangle_vertices(triangle, mode.texture_perspective());
        let to_neutral = |idx: usize| {
            let v = tv.vertex(idx);
            NeutralTriangleVertex {
                x: v.x(),
                y: v.y(),
                z: v.z(),
                w: v.w(),
                texcoord: v.texcoord(),
                color: v.color(),
            }
        };
        let vertices = [to_neutral(0), to_neutral(1), to_neutral(2)];
        let tile_idx = triangle.tile().array_index() as u8;
        let tiles = self.current_tiles(state, tile_idx, triangle.level());
        // Keep `tile_binding` and `tmem` consistent with `tiles: Some(tiles)`
        // even when `triangle.flags().textured()` is false (see
        // `emit_perspective_triangle`).
        let tile_binding = tiles.table[usize::from(tile_idx & 7)];
        let tmem = self.current_tmem(tmem_shadow);
        let combiner_constants = CombinerConstantRegisters {
            convert: state.convert(),
            key_r: state.key_r(),
            key_gb: state.key_gb(),
        };
        let retrieved = RetrievedTriangleDraw {
            vertices,
            source: TriangleSource::RawTriangle,
            viewport: None,
            other_mode: mode,
            combine_params: state.combine(),
            tile_binding,
            blend_color: state.blend_color(),
            env_color: state.env_color(),
            prim_color: state.prim_color(),
            fog_color: state.fog_color(),
            scissor,
            prim_depth: state.prim_depth(),
            combiner_constants,
        };
        (retrieved, tmem, Some(tiles))
    }

    pub(crate) fn finish(mut self) -> Option<PendingWidescreenPass> {
        if let Some(target_key) = self.primary_target {
            let active_range = self.compute_active_range(target_key);
            return Some(PendingWidescreenPass {
                target_key,
                active_range,
                touched_ranges: self.touched_ranges,
                replay_pass: WidescreenReplayPass {
                    clear_rgba: self.clear_rgba,
                    ops: self.ops,
                    has_perspective_3d: self.has_perspective_3d,
                    complete: self.complete,
                },
            });
        }
        // Pure non-3D task (either a 2D/ortho scene clear that must clear any
        // stale 3D pass, or a Task-2 HUD overlay that can append onto Task 1).
        if !self.multiple_non3d_targets {
            if let Some(target_key) = self.single_non3d_target {
                let addr = target_key.address().get();
                let clear_rgba = self
                    .cleared_color_targets
                    .get(&addr)
                    .map(|(c, _, is_exact)| if *is_exact { *c } else { [0, 0, 0, 255] });
                let ops = self.pre3d_ops_by_target.remove(&addr).unwrap_or_default();
                let active_range = self.compute_active_range(target_key);
                return Some(PendingWidescreenPass {
                    target_key,
                    active_range,
                    touched_ranges: self.touched_ranges,
                    replay_pass: WidescreenReplayPass {
                        clear_rgba,
                        ops,
                        has_perspective_3d: false,
                        complete: self.complete,
                    },
                });
            }
        }
        None
    }
}

/// Expand or shift an RDP quarter-pixel scissor onto the widescreen host canvas.
///
/// - For genuine full-width 3D perspective draws: edges flush with the guest
///   4:3 left/right boundary (`<= 4 px` margin) expand to `[0, wide_width)`,
///   while interior sub-scissors shift by `+pad_left`. Vertical bounds never
///   change (preserving horizontal split-screen and letterbox bars).
/// - For 2D HUD / `TextureRectangle` / orthographic draws and inset/vertical-
///   split-screen 3D viewports: BOTH horizontal bounds shift by `+pad_left` so
///   overlays stay cleanly anchored inside the centered 4:3 safe area.
pub(crate) fn expand_scissor_for_widescreen(
    scissor: RdpScissorRect,
    layout: WidescreenCanvasLayout,
    expand_horizontal_edges: bool,
) -> RdpScissorRect {
    let pad_q2 = u16::try_from(layout.pad_left.saturating_mul(4)).unwrap_or(u16::MAX);
    let guest_w_q2 = u16::try_from(layout.guest_width.saturating_mul(4)).unwrap_or(u16::MAX);
    let wide_w_q2 = u16::try_from(layout.wide_width.saturating_mul(4)).unwrap_or(u16::MAX);
    // Allow up to 16 native pixels (~5% of 320px) of horizontal TV-overscan
    // scissor inset on genuine full-width 3D perspective passes (consistent
    // with `WidescreenViewport::is_full_width`). 2D HUD / orthographic passes
    // call this with `expand_horizontal_edges == false` and are never widened.
    let margin_q2: u16 = 64;

    let ulx = if expand_horizontal_edges && scissor.upper_left_x() <= margin_q2 {
        0
    } else {
        scissor.upper_left_x().saturating_add(pad_q2).min(wide_w_q2)
    };
    let lrx = if expand_horizontal_edges
        && scissor.lower_right_x() >= guest_w_q2.saturating_sub(margin_q2)
    {
        wide_w_q2
    } else {
        scissor
            .lower_right_x()
            .saturating_add(pad_q2)
            .min(wide_w_q2)
    };
    RdpScissorRect::from_wire_quarter_pixels(
        scissor.mode(),
        ulx,
        scissor.upper_left_y(),
        lrx,
        scissor.lower_right_y(),
    )
}

#[derive(Clone, Copy)]
struct ClipVert {
    clip: [f32; 4],
    s_texel_q5: f32,
    t_texel_q5: f32,
    rgba: [f32; 4],
}

impl ClipVert {
    fn lerp(a: Self, b: Self, t: f32) -> Self {
        let mix = |x: f32, y: f32| x + (y - x) * t;
        Self {
            clip: [
                mix(a.clip[0], b.clip[0]),
                mix(a.clip[1], b.clip[1]),
                mix(a.clip[2], b.clip[2]),
                mix(a.clip[3], b.clip[3]),
            ],
            s_texel_q5: mix(a.s_texel_q5, b.s_texel_q5),
            t_texel_q5: mix(a.t_texel_q5, b.t_texel_q5),
            rgba: [
                mix(a.rgba[0], b.rgba[0]),
                mix(a.rgba[1], b.rgba[1]),
                mix(a.rgba[2], b.rgba[2]),
                mix(a.rgba[3], b.rgba[3]),
            ],
        }
    }
}

/// Clip a genuine 3D perspective triangle in homogeneous clip space against
/// the widened horizontal frustum `[-x_limit * w, +x_limit * w]`, project into
/// the expanded widescreen canvas `[0, wide_width) × [0, guest_height)` with
/// ZERO horizontal stretch (`screen_x = pad_left + vp.tx + ndc_x * vp.sx`),
/// apply face culling and fog, and return the resulting fan of host
/// [`RasterVertex`] triples.
#[cfg(test)]
pub(crate) fn widen_clip_and_project_triangle(
    tri: &WidescreenGbiTriangle,
    layout: WidescreenCanvasLayout,
    widen_frustum: bool,
) -> Vec<[RasterVertex; 3]> {
    let mut out = Vec::new();
    widen_clip_and_project_triangle_into(tri, layout, widen_frustum, &mut out);
    out
}

fn widen_clip_and_project_triangle_into(
    tri: &WidescreenGbiTriangle,
    layout: WidescreenCanvasLayout,
    widen_frustum: bool,
    out: &mut Vec<[RasterVertex; 3]>,
) {
    out.clear();
    if tri
        .verts
        .iter()
        .any(|v| !v.clip.iter().all(|c| c.is_finite()))
    {
        return;
    }
    let vp = tri.viewport;
    let clip_x = if widen_frustum {
        layout.horizontal_clip_limit().max(1.0)
    } else {
        1.0
    };
    let neg_x = clip_x.max(1.0);
    let pos_x = clip_x.max(1.0);
    let neg_y = 2.0f32;
    let pos_y = 2.0f32;

    const MAX_POLY: usize = 10;
    let zero = ClipVert {
        clip: [0.0; 4],
        s_texel_q5: 0.0,
        t_texel_q5: 0.0,
        rgba: [0.0; 4],
    };
    let mut poly = [zero; MAX_POLY];
    let mut all_inside = true;
    for i in 0..3 {
        let c = tri.verts[i].clip;
        if !(c[3] > 1e-6
            && c[0] >= -neg_x * c[3]
            && c[0] <= pos_x * c[3]
            && c[1] >= -neg_y * c[3]
            && c[1] <= pos_y * c[3]
            && c[2] >= -c[3]
            && c[2] <= c[3])
        {
            all_inside = false;
        }
        poly[i] = ClipVert {
            clip: c,
            s_texel_q5: tri.verts[i].s_texel_q5,
            t_texel_q5: tri.verts[i].t_texel_q5,
            rgba: tri.verts[i].rgba,
        };
    }
    let mut count = 3usize;

    if !all_inside {
        let signed_dist = |plane: usize, c: [f32; 4]| -> f32 {
            match plane {
                0 => neg_x * c[3] + c[0],
                1 => pos_x * c[3] - c[0],
                2 => neg_y * c[3] + c[1],
                3 => pos_y * c[3] - c[1],
                4 => c[3] + c[2],
                5 => c[3] - c[2],
                _ => unreachable!(),
            }
        };
        let mut next = [zero; MAX_POLY];
        for plane in 0..6 {
            if count < 3 {
                return;
            }
            let mut next_count = 0usize;
            for i in 0..count {
                let a = poly[i];
                let b = poly[(i + 1) % count];
                let da = signed_dist(plane, a.clip);
                let db = signed_dist(plane, b.clip);
                let a_in = da >= 0.0;
                let b_in = db >= 0.0;
                if a_in {
                    if next_count >= MAX_POLY {
                        return;
                    }
                    next[next_count] = a;
                    next_count += 1;
                }
                if a_in != b_in {
                    let denom = da - db;
                    if denom.abs() > 1e-12 {
                        let t = (da / denom).clamp(0.0, 1.0);
                        if next_count >= MAX_POLY {
                            return;
                        }
                        next[next_count] = ClipVert::lerp(a, b, t);
                        next_count += 1;
                    }
                }
            }
            poly[..next_count].copy_from_slice(&next[..next_count]);
            count = next_count;
        }
        if count < 3 {
            return;
        }
    }

    let pad_x = layout.pad_left as f32;
    #[derive(Clone, Copy)]
    struct ProjVert {
        sx: f32,
        sy: f32,
        sz_norm: f32,
        w_abs: f32,
        uv: [f32; 2],
        color: [f32; 4],
    }

    let zero_pv = ProjVert {
        sx: 0.0,
        sy: 0.0,
        sz_norm: 0.0,
        w_abs: 1.0,
        uv: [0.0; 2],
        color: [0.0; 4],
    };
    let mut proj = [zero_pv; MAX_POLY];
    for (dst, cv) in proj[..count].iter_mut().zip(&poly[..count]) {
        let w = cv.clip[3];
        if !w.is_finite() || w <= 1e-6 {
            return;
        }
        let inv_w = 1.0 / w;
        let ndc_x = cv.clip[0] * inv_w;
        let ndc_y = cv.clip[1] * inv_w;
        let ndc_z = cv.clip[2] * inv_w;
        if !ndc_x.is_finite() || !ndc_y.is_finite() || !ndc_z.is_finite() {
            return;
        }
        let sx = pad_x + vp.tx + ndc_x * vp.sx;
        let sy = vp.ty - ndc_y * vp.sy;
        let sz_raw = (vp.tz + ndc_z * vp.sz) * 32.0;
        let sz_norm = sz_raw.clamp(0.0, 32767.0) / 32768.0;
        let mut rgba = tri.flat_rgba.unwrap_or(cv.rgba);
        if tri.fog_enabled {
            rgba[3] = tri.fog.alpha_for_ndc_z(ndc_z);
        }
        *dst = ProjVert {
            sx,
            sy,
            sz_norm,
            w_abs: w,
            uv: [
                cv.s_texel_q5 * tri.texture_scale[0],
                cv.t_texel_q5 * tri.texture_scale[1],
            ],
            color: [
                rgba[0] / 255.0,
                rgba[1] / 255.0,
                rgba[2] / 255.0,
                rgba[3] / 255.0,
            ],
        };
    }

    for i in 1..(count - 1) {
        let tri_verts = [&proj[0], &proj[i], &proj[i + 1]];
        let area = (tri_verts[1].sx - tri_verts[0].sx) * (tri_verts[2].sy - tri_verts[0].sy)
            - (tri_verts[2].sx - tri_verts[0].sx) * (tri_verts[1].sy - tri_verts[0].sy);
        if area == 0.0 || (tri.cull_front && tri.cull_back) {
            continue;
        }
        let is_front = area < 0.0;
        if (is_front && tri.cull_front) || (!is_front && tri.cull_back) {
            continue;
        }
        let w_min = tri_verts
            .iter()
            .map(|v| v.w_abs)
            .fold(f32::INFINITY, f32::min);
        let projective = tri.texture_perspective && w_min.is_finite() && w_min > 1e-6;
        let make_rv = |v: &ProjVert| RasterVertex {
            position: [
                v.sx,
                v.sy,
                v.sz_norm,
                if projective { v.w_abs / w_min } else { 1.0 },
            ],
            uv: v.uv,
            color: v.color,
        };
        let rv = [
            make_rv(tri_verts[0]),
            make_rv(tri_verts[1]),
            make_rv(tri_verts[2]),
        ];
        if rv
            .iter()
            .flat_map(|v| v.position.iter().chain(&v.uv).chain(&v.color))
            .all(|x| x.is_finite())
        {
            out.push(rv);
        }
    }
}

/// Offset a non-3D draw (`TextureRectangle` or orthographic 2D triangle) into
/// the centered 4:3 safe area `[pad_left, pad_left + guest_width)` with ZERO
/// horizontal stretching.
fn offset_non3d_draw(
    retrieved: &RetrievedTriangleDraw,
    layout: WidescreenCanvasLayout,
) -> RetrievedTriangleDraw {
    let mut shifted = *retrieved;
    let pad_i32 = layout.pad_left as i32;
    let pad_f32 = layout.pad_left as f32;
    if let Some(vp) = shifted.viewport.as_mut() {
        vp.left = vp.left.saturating_add(pad_i32);
        vp.right = vp.right.saturating_add(pad_i32);
    } else {
        for v in &mut shifted.vertices {
            v.x += pad_f32;
        }
    }
    if let Some(scissor) = shifted.scissor {
        shifted.scissor = Some(expand_scissor_for_widescreen(scissor, layout, false));
    }
    shifted
}

fn unit_rect_vertices() -> [[NeutralTriangleVertex; 3]; 2] {
    let at = |x, y| NeutralTriangleVertex {
        x,
        y,
        z: 0.0,
        w: 1.0,
        color: [0.0; 4],
        texcoord: [0.0; 2],
    };
    [
        [at(-1.0, 1.0), at(-1.0, -1.0), at(1.0, 1.0)],
        [at(1.0, 1.0), at(-1.0, -1.0), at(1.0, -1.0)],
    ]
}

fn combine_reads_texels(combine: CombineParams, two_cycle: bool) -> bool {
    let slots = [
        (ColorInputSlot::A, AlphaInputSlot::A),
        (ColorInputSlot::B, AlphaInputSlot::B),
        (ColorInputSlot::C, AlphaInputSlot::C),
        (ColorInputSlot::D, AlphaInputSlot::D),
    ];
    let cycles: &[bool] = if two_cycle { &[false, true] } else { &[true] };
    for &last in cycles {
        for (color, alpha) in slots {
            if matches!(
                combine.decode_color(color, last),
                ColorInput::Texel0
                    | ColorInput::Texel0Alpha
                    | ColorInput::Texel1
                    | ColorInput::Texel1Alpha
            ) {
                return true;
            }
            if matches!(
                combine.decode_alpha(alpha, last),
                AlphaInput::Texel0 | AlphaInput::Texel1
            ) {
                return true;
            }
        }
    }
    false
}

/// True when `rect` spans the full guest 4:3 width within TV overscan margins
/// (`<= 16 px` on each horizontal edge and at least 75% of guest width).
fn rect_covers_full_width_with_overscan(rect: HleReplayRect, guest_w: u32) -> bool {
    guest_w > 0
        && rect.x0 <= OVERSCAN_MARGIN_X
        && rect.x1 >= guest_w.saturating_sub(OVERSCAN_MARGIN_X)
        && rect.x1.saturating_sub(rect.x0).saturating_mul(4) >= guest_w.saturating_mul(3)
}

/// True when `rect` spans the full active guest viewport within TV overscan
/// margins (`<= 16 px` horizontal, `<= 24 px` vertical, `>= 75%` of each axis).
fn rect_covers_viewport_with_overscan(rect: HleReplayRect, guest_w: u32, active_h: u32) -> bool {
    active_h > 0
        && rect_covers_full_width_with_overscan(rect, guest_w)
        && rect.y0 <= OVERSCAN_MARGIN_Y
        && rect.y1 >= active_h.saturating_sub(OVERSCAN_MARGIN_Y)
        && rect.y1.saturating_sub(rect.y0).saturating_mul(4) >= active_h.saturating_mul(3)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Non3dWidenPolicy {
    Center,
    ScaleHorizontalSpan { src_left: f32, src_right: f32 },
    StretchTextureRect,
    TileExtendTextureRect,
}

fn can_emit_exact_ortho_gbi(tri: &WidescreenGbiTriangle) -> bool {
    tri.verts.iter().all(|v| {
        v.clip.iter().all(|c| c.is_finite())
            && v.clip[3] > 1e-6
            && v.clip[2].abs() <= v.clip[3] + 1e-4
    })
}

fn project_ortho_gbi_screen_pts(tri: &WidescreenGbiTriangle) -> Option<[[f32; 2]; 3]> {
    let vp = tri.viewport;
    let mut pts = [[0.0f32; 2]; 3];
    for (dst, v) in pts.iter_mut().zip(&tri.verts) {
        let w = v.clip[3];
        if !w.is_finite() || w <= 1e-6 {
            return None;
        }
        let inv_w = 1.0 / w;
        let sx = vp.tx + (v.clip[0] * inv_w) * vp.sx;
        let sy = vp.ty - (v.clip[1] * inv_w) * vp.sy;
        if !sx.is_finite() || !sy.is_finite() {
            return None;
        }
        *dst = [sx, sy];
    }
    let area = (pts[1][0] - pts[0][0]) * (pts[2][1] - pts[0][1])
        - (pts[2][0] - pts[0][0]) * (pts[1][1] - pts[0][1]);
    if area == 0.0 || (tri.cull_front && tri.cull_back) {
        return None;
    }
    let is_front = area < 0.0;
    if (is_front && tri.cull_front) || (!is_front && tri.cull_back) {
        return None;
    }
    Some(pts)
}

fn project_ortho_gbi_raster_verts(
    tri: &WidescreenGbiTriangle,
    layout: WidescreenCanvasLayout,
    policy: Non3dWidenPolicy,
) -> Option<[RasterVertex; 3]> {
    let pts = project_ortho_gbi_screen_pts(tri)?;
    let vp = tri.viewport;
    let w_min = tri
        .verts
        .iter()
        .map(|v| v.clip[3])
        .fold(f32::INFINITY, f32::min);
    let projective = tri.textured && tri.texture_perspective && w_min.is_finite() && w_min > 1e-6;
    let pad_x = layout.pad_left as f32;
    let mut out = [RasterVertex {
        position: [0.0; 4],
        uv: [0.0; 2],
        color: [0.0; 4],
    }; 3];
    for i in 0..3 {
        let v = &tri.verts[i];
        let w = v.clip[3];
        let ndc_z = v.clip[2] / w;
        if !ndc_z.is_finite() {
            return None;
        }
        let sx = match policy {
            Non3dWidenPolicy::ScaleHorizontalSpan {
                src_left,
                src_right,
            } if src_right - src_left > 1e-4 => {
                (pts[i][0] - src_left) * (layout.wide_width as f32 / (src_right - src_left))
            }
            _ => pts[i][0] + pad_x,
        };
        let sy = pts[i][1];
        let sz_norm = ((vp.tz + ndc_z * vp.sz) * 32.0).clamp(0.0, 32767.0) / 32768.0;
        let uv = if tri.textured {
            [
                v.s_texel_q5 * tri.texture_scale[0],
                v.t_texel_q5 * tri.texture_scale[1],
            ]
        } else {
            [0.0, 0.0]
        };
        let color = if tri.shaded {
            let mut rgba = tri.flat_rgba.unwrap_or(v.rgba);
            if tri.fog_enabled {
                rgba[3] = tri.fog.alpha_for_ndc_z(ndc_z);
            }
            [
                rgba[0] / 255.0,
                rgba[1] / 255.0,
                rgba[2] / 255.0,
                rgba[3] / 255.0,
            ]
        } else {
            [0.0; 4]
        };
        let rv = RasterVertex {
            position: [sx, sy, sz_norm, if projective { w / w_min } else { 1.0 }],
            uv,
            color,
        };
        if !rv
            .position
            .iter()
            .chain(&rv.uv)
            .chain(&rv.color)
            .all(|x| x.is_finite())
        {
            return None;
        }
        out[i] = rv;
    }
    Some(out)
}

/// 2D Sutherland-Hodgman clip of screen-space triangle `pts` against the
/// viewport `[0, gw] x [0, gh]`, returning clipped `(min_x, max_x, min_y, max_y, area)`.
fn clipped_tri_bounds_and_area(
    pts: [[f32; 2]; 3],
    gw: f32,
    gh: f32,
) -> Option<(f32, f32, f32, f32, f32)> {
    const MAX_V: usize = 8;
    let mut poly = [[0.0f32; 2]; MAX_V];
    poly[0] = pts[0];
    poly[1] = pts[1];
    poly[2] = pts[2];
    let mut count = 3usize;
    let mut next = [[0.0f32; 2]; MAX_V];

    let signed_dist = |edge: usize, p: [f32; 2]| match edge {
        0 => p[0],
        1 => gw - p[0],
        2 => p[1],
        3 => gh - p[1],
        _ => unreachable!(),
    };
    for edge in 0..4 {
        if count < 3 {
            return None;
        }
        let mut next_count = 0usize;
        for i in 0..count {
            let a = poly[i];
            let b = poly[(i + 1) % count];
            let da = signed_dist(edge, a);
            let db = signed_dist(edge, b);
            let a_in = da >= 0.0;
            let b_in = db >= 0.0;
            if a_in {
                if next_count >= MAX_V {
                    return None;
                }
                next[next_count] = a;
                next_count += 1;
            }
            if a_in != b_in {
                let denom = da - db;
                if denom.abs() > 1e-12 {
                    let t = (da / denom).clamp(0.0, 1.0);
                    if next_count >= MAX_V {
                        return None;
                    }
                    next[next_count] = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
                    next_count += 1;
                }
            }
        }
        poly[..next_count].copy_from_slice(&next[..next_count]);
        count = next_count;
    }
    if count < 3 {
        return None;
    }
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut area2 = 0.0f32;
    for i in 0..count {
        let a = poly[i];
        let b = poly[(i + 1) % count];
        min_x = min_x.min(a[0]);
        max_x = max_x.max(a[0]);
        min_y = min_y.min(a[1]);
        max_y = max_y.max(a[1]);
        area2 += a[0] * b[1] - b[0] * a[1];
    }
    let area = 0.5 * area2.abs();
    (area > 1e-4).then_some((min_x, max_x, min_y, max_y, area))
}

fn non3d_screen_tri_pts(op: &WidescreenReplayOp) -> Option<([[f32; 2]; 3], OtherMode, CombineParams)> {
    match op {
        WidescreenReplayOp::Non3dDraw { retrieved, .. }
            if retrieved.source == TriangleSource::RawTriangle && retrieved.viewport.is_none() =>
        {
            let v = &retrieved.vertices;
            let pts = [[v[0].x, v[0].y], [v[1].x, v[1].y], [v[2].x, v[2].y]];
            pts.iter()
                .all(|p| p[0].is_finite() && p[1].is_finite())
                .then_some((pts, retrieved.other_mode, retrieved.combine_params))
        }
        WidescreenReplayOp::OrthoGbiTriangle {
            tri,
            other_mode,
            combine_params,
            ..
        } => Some((project_ortho_gbi_screen_pts(tri)?, *other_mode, *combine_params)),
        _ => None,
    }
}

fn texrect_scissored_rect(
    retrieved: &RetrievedTriangleDraw,
    guest_w: u32,
    guest_h: u32,
) -> Option<HleReplayRect> {
    let vp = retrieved.viewport?;
    if vp.left >= vp.right || vp.top >= vp.bottom {
        return None;
    }
    let mut x0 = vp.left.max(0) as u32;
    let mut y0 = vp.top.max(0) as u32;
    let mut x1 = (vp.right.max(0) as u32).min(guest_w);
    let mut y1 = (vp.bottom.max(0) as u32).min(guest_h);
    if let Some(sc) = retrieved.scissor {
        x0 = x0.max(sc.first_column());
        y0 = y0.max(u32::from(sc.upper_left_y()).div_ceil(4));
        x1 = x1.min(sc.column_limit());
        y1 = y1.min(u32::from(sc.lower_right_y()).div_ceil(4));
    }
    let rect = HleReplayRect { x0, y0, x1, y1 };
    (!rect.is_empty()).then_some(rect)
}

fn texrect_horizontal_texcoord_gradient(retrieved: &RetrievedTriangleDraw) -> Option<(f32, f32)> {
    let vp = retrieved.viewport?;
    let old_w = (vp.right - vp.left) as f32;
    if old_w <= 0.0 {
        return None;
    }
    let verts = &retrieved.vertices;
    for i in 0..3 {
        for j in (i + 1)..3 {
            let a = verts[i];
            let b = verts[j];
            if (a.y - b.y).abs() <= 1e-4 && (a.x - b.x).abs() > 1.0 {
                let (left_v, right_v) = if a.x < b.x { (a, b) } else { (b, a) };
                let ds_dx = (right_v.texcoord[0] - left_v.texcoord[0]) / old_w;
                let dt_dx = (right_v.texcoord[1] - left_v.texcoord[1]) / old_w;
                if ds_dx.is_finite() && dt_dx.is_finite() {
                    return Some((ds_dx, dt_dx));
                }
            }
        }
    }
    None
}

fn texrect_can_tile_extend(retrieved: &RetrievedTriangleDraw) -> bool {
    let tile = retrieved.tile_binding;
    if tile.bound == 0 {
        return false;
    }
    let Some((ds_dx, dt_dx)) = texrect_horizontal_texcoord_gradient(retrieved) else {
        return false;
    };
    let s_varies = ds_dx.abs() > 1e-6;
    let t_varies = dt_dx.abs() > 1e-6;
    if !s_varies && !t_varies {
        return false;
    }
    let s_ok = !s_varies || (tile.mask_s > 0 && tile.mode_s_clamp == 0);
    let t_ok = !t_varies || (tile.mask_t > 0 && tile.mode_t_clamp == 0);
    s_ok && t_ok
}

fn classify_non3d_widening(
    ops: &[WidescreenReplayOp],
    layout: WidescreenCanvasLayout,
) -> Vec<Non3dWidenPolicy> {
    let mut policies = vec![Non3dWidenPolicy::Center; ops.len()];
    if !layout.mode.is_widened() || layout.guest_width == 0 || layout.guest_height == 0 {
        return policies;
    }
    let first_persp = ops
        .iter()
        .position(|op| matches!(op, WidescreenReplayOp::Perspective3dTriangle { .. }))
        .unwrap_or(ops.len());

    // Infer the active visible height from perspective 3D scissors so targets
    // with inflated TargetRows height (e.g. 320x720 triple-buffer clear history)
    // still evaluate vertical coverage ratios against their actual 240p/480p
    // viewport height.
    let mut max_persp_y = 0u32;
    for op in ops {
        if let WidescreenReplayOp::Perspective3dTriangle { scissor, .. } = op {
            max_persp_y = max_persp_y.max(u32::from(scissor.lower_right_y()).div_ceil(4));
        }
    }
    let effective_h =
        if max_persp_y > 0 && max_persp_y.saturating_add(OVERSCAN_MARGIN_Y) < layout.guest_height {
            max_persp_y.max(240).min(layout.guest_height)
        } else {
            layout.guest_height
        };

    let gw = layout.guest_width as f32;
    let gh = effective_h as f32;
    let edge_l = OVERSCAN_MARGIN_X as f32 + 1.0;
    let edge_r = layout.guest_width.saturating_sub(OVERSCAN_MARGIN_X) as f32 - 1.0;

    // Pass 1: individual pre-3D full-width background quads and repeating-tile
    // or untextured full-width pre-3D TextureRectangles.
    for (idx, op) in ops.iter().enumerate().take(first_persp) {
        if let Some((pts, mode, _)) = non3d_screen_tri_pts(op) {
            if mode.depth_compare_enabled() || mode.depth_update_enabled() {
                continue;
            }
            if let Some((min_x, max_x, _, _, _)) = clipped_tri_bounds_and_area(pts, gw, gh) {
                if min_x <= edge_l && max_x >= edge_r && (max_x - min_x) >= gw * 0.75 {
                    let src_left = min_x.clamp(0.0, OVERSCAN_MARGIN_X as f32);
                    let src_right = max_x.clamp(edge_r + 1.0, gw);
                    if src_right > src_left + 1.0 {
                        policies[idx] = Non3dWidenPolicy::ScaleHorizontalSpan {
                            src_left,
                            src_right,
                        };
                    }
                }
            }
            continue;
        }
        let WidescreenReplayOp::Non3dDraw { retrieved, .. } = op else {
            continue;
        };
        let mode = retrieved.other_mode;
        if mode.depth_compare_enabled() || mode.depth_update_enabled() {
            continue;
        }
        if retrieved.source == TriangleSource::TextureRectangle {
            if let Some(rect) =
                texrect_scissored_rect(retrieved, layout.guest_width, layout.guest_height)
            {
                if rect_covers_full_width_with_overscan(rect, layout.guest_width) {
                    if texrect_can_tile_extend(retrieved) {
                        policies[idx] = Non3dWidenPolicy::TileExtendTextureRect;
                    } else if mode.cycle_type() != CycleType::Copy
                        && !combine_reads_texels(
                            retrieved.combine_params,
                            mode.cycle_type() == CycleType::TwoCycle,
                        )
                    {
                        policies[idx] = Non3dWidenPolicy::StretchTextureRect;
                    }
                }
            }
        }
    }

    // Pass 2: contiguous pre-3D tiled ortho skybox grids (multiple depthless
    // screen triangles that together tile across the full guest width with
    // >= 75% clipped on-screen solid area coverage over a substantial sky band).
    let mut run_start: Option<usize> = None;
    let finalize_run = |start: usize, end: usize, policies: &mut [Non3dWidenPolicy]| {
        if end.saturating_sub(start) < 2 {
            return;
        }
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut total_area = 0.0f32;
        let mut visible_tris = 0usize;
        for op in &ops[start..end] {
            let Some((pts, _, _)) = non3d_screen_tri_pts(op) else {
                continue;
            };
            if let Some((x0, x1, y0, y1, area)) = clipped_tri_bounds_and_area(pts, gw, gh) {
                min_x = min_x.min(x0);
                max_x = max_x.max(x1);
                min_y = min_y.min(y0);
                max_y = max_y.max(y1);
                total_area += area;
                visible_tris += 1;
            }
        }
        if visible_tris < 2 {
            return;
        }
        let span_w = max_x - min_x;
        let span_h = max_y - min_y;
        if min_x <= edge_l
            && max_x >= edge_r
            && span_w >= gw * 0.75
            && span_h >= gh * 0.35
            && total_area >= 0.75 * span_w * span_h
        {
            let src_left = min_x.clamp(0.0, OVERSCAN_MARGIN_X as f32);
            let src_right = max_x.clamp(edge_r + 1.0, gw);
            if src_right > src_left + 1.0 {
                for p in &mut policies[start..end] {
                    *p = Non3dWidenPolicy::ScaleHorizontalSpan {
                        src_left,
                        src_right,
                    };
                }
            }
        }
    };
    for (idx, op) in ops.iter().enumerate().take(first_persp) {
        let is_unmarked_pre3d_tri = policies[idx] == Non3dWidenPolicy::Center
            && non3d_screen_tri_pts(op).is_some_and(|(_, mode, _)| {
                !mode.depth_compare_enabled() && !mode.depth_update_enabled()
            });
        if is_unmarked_pre3d_tri {
            if run_start.is_none() {
                run_start = Some(idx);
            }
        } else if let Some(start) = run_start.take() {
            finalize_run(start, idx, &mut policies);
        }
    }
    if let Some(start) = run_start.take() {
        finalize_run(start, first_persp, &mut policies);
    }

    // Pass 3: post-3D full-viewport untextured color fades drawn as
    // TextureRectangles or ortho triangles (never stretches textured HUD).
    let edge_t = OVERSCAN_MARGIN_Y as f32 + 1.0;
    let edge_b = effective_h.saturating_sub(OVERSCAN_MARGIN_Y) as f32 - 1.0;
    for (idx, op) in ops.iter().enumerate().skip(first_persp) {
        if let Some((pts, mode, combine)) = non3d_screen_tri_pts(op) {
            if mode.depth_compare_enabled()
                || mode.depth_update_enabled()
                || mode.cycle_type() == CycleType::Copy
                || combine_reads_texels(combine, mode.cycle_type() == CycleType::TwoCycle)
            {
                continue;
            }
            if let Some((min_x, max_x, min_y, max_y, _)) = clipped_tri_bounds_and_area(pts, gw, gh)
            {
                if min_x <= edge_l
                    && max_x >= edge_r
                    && min_y <= edge_t
                    && max_y >= edge_b
                    && (max_x - min_x) >= gw * 0.75
                    && (max_y - min_y) >= gh * 0.75
                {
                    let src_left = min_x.clamp(0.0, OVERSCAN_MARGIN_X as f32);
                    let src_right = max_x.clamp(edge_r + 1.0, gw);
                    if src_right > src_left + 1.0 {
                        policies[idx] = Non3dWidenPolicy::ScaleHorizontalSpan {
                            src_left,
                            src_right,
                        };
                    }
                }
            }
            continue;
        }
        let WidescreenReplayOp::Non3dDraw { retrieved, .. } = op else {
            continue;
        };
        let mode = retrieved.other_mode;
        if mode.depth_compare_enabled()
            || mode.depth_update_enabled()
            || mode.cycle_type() == CycleType::Copy
            || combine_reads_texels(
                retrieved.combine_params,
                mode.cycle_type() == CycleType::TwoCycle,
            )
        {
            continue;
        }
        if retrieved.source == TriangleSource::TextureRectangle {
            if let Some(rect) =
                texrect_scissored_rect(retrieved, layout.guest_width, layout.guest_height)
            {
                if rect_covers_viewport_with_overscan(rect, layout.guest_width, effective_h) {
                    policies[idx] = Non3dWidenPolicy::StretchTextureRect;
                }
            }
        }
    }

    policies
}

fn transform_non3d_draw(
    retrieved: &RetrievedTriangleDraw,
    layout: WidescreenCanvasLayout,
    policy: Non3dWidenPolicy,
) -> RetrievedTriangleDraw {
    match policy {
        Non3dWidenPolicy::Center => offset_non3d_draw(retrieved, layout),
        Non3dWidenPolicy::ScaleHorizontalSpan {
            src_left,
            src_right,
        } => {
            let mut widened = *retrieved;
            let span = src_right - src_left;
            if span > 1e-4 {
                let scale_x = layout.wide_width as f32 / span;
                for v in &mut widened.vertices {
                    v.x = (v.x - src_left) * scale_x;
                }
            }
            if let Some(scissor) = widened.scissor {
                widened.scissor = Some(expand_scissor_for_widescreen(scissor, layout, true));
            }
            widened
        }
        Non3dWidenPolicy::StretchTextureRect => {
            let mut widened = *retrieved;
            if let Some(vp) = widened.viewport.as_mut() {
                vp.left = 0;
                vp.right = layout.wide_width as i32;
            }
            if let Some(scissor) = widened.scissor {
                widened.scissor = Some(expand_scissor_for_widescreen(scissor, layout, true));
            }
            widened
        }
        Non3dWidenPolicy::TileExtendTextureRect => {
            let Some((ds_dx, dt_dx)) = texrect_horizontal_texcoord_gradient(retrieved) else {
                return offset_non3d_draw(retrieved, layout);
            };
            let mut widened = *retrieved;
            let Some(vp) = widened.viewport.as_mut() else {
                return offset_non3d_draw(retrieved, layout);
            };
            let old_left_wide = vp.left.saturating_add(layout.pad_left as i32);
            let old_right_wide = vp.right.saturating_add(layout.pad_left as i32);
            let delta_left = -(old_left_wide as f32);
            let delta_right = (layout.wide_width as i32 - old_right_wide) as f32;
            vp.left = 0;
            vp.right = layout.wide_width as i32;
            for v in &mut widened.vertices {
                let delta = if v.x < 0.0 { delta_left } else { delta_right };
                v.texcoord[0] += ds_dx * delta;
                v.texcoord[1] += dt_dx * delta;
            }
            // Shift wrapped coordinates by an exact integer multiple of the
            // tile's unshifted wrap period (accounting for `shift_s` / `shift_t`)
            // so extrapolated wing texcoords stay non-negative with exact phase.
            let tile = widened.tile_binding;
            if ds_dx.abs() > 1e-6 && tile.mask_s > 0 && tile.mode_s_clamp == 0 {
                let period =
                    tile_wrap_unshifted_period(tile.mask_s, tile.shift_s, tile.mode_s_mirror);
                let min_s = widened
                    .vertices
                    .iter()
                    .map(|v| v.texcoord[0])
                    .fold(f32::INFINITY, f32::min);
                if min_s < 0.0 && period > 0.0 {
                    let shift = (-min_s / period).ceil() * period;
                    for v in &mut widened.vertices {
                        v.texcoord[0] += shift;
                    }
                }
            }
            if dt_dx.abs() > 1e-6 && tile.mask_t > 0 && tile.mode_t_clamp == 0 {
                let period =
                    tile_wrap_unshifted_period(tile.mask_t, tile.shift_t, tile.mode_t_mirror);
                let min_t = widened
                    .vertices
                    .iter()
                    .map(|v| v.texcoord[1])
                    .fold(f32::INFINITY, f32::min);
                if min_t < 0.0 && period > 0.0 {
                    let shift = (-min_t / period).ceil() * period;
                    for v in &mut widened.vertices {
                        v.texcoord[1] += shift;
                    }
                }
            }
            if let Some(scissor) = widened.scissor {
                widened.scissor = Some(expand_scissor_for_widescreen(scissor, layout, true));
            }
            widened
        }
    }
}

/// Unshifted texel period whose post-`G_SETTILE` shift value equals one exact
/// wrap/mirror cycle (`(1 << mask) * (mirror ? 2 : 1)` shifted texels).
fn tile_wrap_unshifted_period(mask: u32, shift: u32, mirror: u32) -> f32 {
    let base = (1u64 << mask.min(15)) * if mirror != 0 { 2 } else { 1 };
    let unshifted = match shift {
        0 => base as f64,
        1..=10 => (base as f64) * (1u64 << shift) as f64,
        11..=15 => (base as f64) / (1u64 << (16 - shift)) as f64,
        _ => base as f64,
    };
    unshifted as f32
}

/// Lower a committed [`WidescreenReplayPass`] into a [`HostReplay`] targeting
/// the expanded widescreen raster `layout.wide_extent() * scale`.
pub(crate) fn build_widescreen_host_replay(
    pass: &WidescreenReplayPass,
    layout: WidescreenCanvasLayout,
    scale: u32,
    sprite_filter: PresentationSpriteFilter,
    fidelity: crate::production::presentation_geometry::PresentationFidelity,
    max_anisotropy: u16,
) -> HostReplay {
    let wide_guest = layout.wide_extent();
    let mut out = HostReplay::default();
    let non3d_policies = classify_non3d_widening(&pass.ops, layout);
    let mut fan_scratch: Vec<[RasterVertex; 3]> = Vec::with_capacity(8);

    for (op_idx, op) in pass.ops.iter().enumerate() {
        match op {
            WidescreenReplayOp::ColorFill {
                rect,
                rgba,
                is_full_clear,
            } => {
                if *is_full_clear && pass.clear_rgba == Some(*rgba) {
                    continue;
                }
                let mapped = if *is_full_clear
                    || rect_covers_full_width_with_overscan(*rect, layout.guest_width)
                {
                    Rect {
                        x0: 0,
                        y0: rect.y0,
                        x1: layout.wide_width,
                        y1: rect.y1,
                    }
                } else {
                    Rect {
                        x0: rect.x0.saturating_add(layout.pad_left),
                        y0: rect.y0,
                        x1: rect.x1.saturating_add(layout.pad_left),
                        y1: rect.y1,
                    }
                };
                append_solid_rect(&mut out, wide_guest, scale, mapped, *rgba, None);
            }
            WidescreenReplayOp::PackedColorFill {
                rect,
                even_rgba16,
                odd_rgba16,
            } => {
                let mapped = if rect_covers_full_width_with_overscan(*rect, layout.guest_width) {
                    Rect {
                        x0: 0,
                        y0: rect.y0,
                        x1: layout.wide_width,
                        y1: rect.y1,
                    }
                } else {
                    Rect {
                        x0: rect.x0.saturating_add(layout.pad_left),
                        y0: rect.y0,
                        x1: rect.x1.saturating_add(layout.pad_left),
                        y1: rect.y1,
                    }
                };
                // On an expanded canvas with odd `pad_left` (e.g. 320-wide 16:9
                // has `pad_left = 53`), guest column `gx` lands at expanded
                // column `gx + pad_left` of opposite parity. Swap the packed
                // halfwords so guest even/odd columns keep exact hardware parity.
                let (even_rgba16, odd_rgba16) = if layout.pad_left & 1 != 0 {
                    (*odd_rgba16, *even_rgba16)
                } else {
                    (*even_rgba16, *odd_rgba16)
                };
                append_packed_fill(
                    &mut out,
                    wide_guest,
                    scale,
                    mapped,
                    even_rgba16,
                    odd_rgba16,
                );
            }
            WidescreenReplayOp::DepthFill {
                rect,
                depth_norm,
                is_full_clear,
            } => {
                let mapped = if *is_full_clear
                    || rect_covers_viewport_with_overscan(
                        *rect,
                        layout.guest_width,
                        layout.guest_height,
                    )
                {
                    Rect {
                        x0: 0,
                        y0: 0,
                        x1: layout.wide_width,
                        y1: layout.guest_height,
                    }
                } else if rect_covers_full_width_with_overscan(*rect, layout.guest_width) {
                    Rect {
                        x0: 0,
                        y0: rect.y0,
                        x1: layout.wide_width,
                        y1: rect.y1,
                    }
                } else {
                    Rect {
                        x0: rect.x0.saturating_add(layout.pad_left),
                        y0: rect.y0,
                        x1: rect.x1.saturating_add(layout.pad_left),
                        y1: rect.y1,
                    }
                };
                append_solid_rect(
                    &mut out,
                    wide_guest,
                    scale,
                    mapped,
                    [0; 4],
                    Some(*depth_norm),
                );
            }
            WidescreenReplayOp::ShadedFillRect {
                draws,
                rect,
                tmem,
                tiles,
            } => {
                let widen_h = rect_covers_full_width_with_overscan(*rect, layout.guest_width);
                let draw_tiles = tiles.map(|t| DrawTiles {
                    table: t.table,
                    base: t.base,
                    max_level: t.max_level,
                });
                for draw in draws {
                    let mut mapped = *draw;
                    if let Some(vp) = mapped.viewport.as_mut() {
                        if widen_h {
                            vp.left = 0;
                            vp.right = layout.wide_width as i32;
                        } else {
                            vp.left = vp.left.saturating_add(layout.pad_left as i32);
                            vp.right = vp.right.saturating_add(layout.pad_left as i32);
                        }
                    }
                    if let Some(scissor) = mapped.scissor {
                        mapped.scissor =
                            Some(expand_scissor_for_widescreen(scissor, layout, widen_h));
                    }
                    append_triangle_draw(
                        &mut out,
                        wide_guest,
                        scale,
                        sprite_filter,
                        fidelity,
                        max_anisotropy,
                        &mapped,
                        **tmem,
                        draw_tiles.as_ref(),
                        None,
                        None,
                    );
                }
            }
            WidescreenReplayOp::Perspective3dTriangle {
                tri,
                other_mode,
                combine_params,
                tile_binding,
                blend_color,
                env_color,
                prim_color,
                fog_color,
                scissor,
                prim_depth,
                combiner_constants,
                tmem,
                tiles,
            } => {
                let full_width = tri.viewport.is_full_width(layout.guest_width);
                let expanded_scissor = expand_scissor_for_widescreen(*scissor, layout, full_width);
                widen_clip_and_project_triangle_into(tri, layout, full_width, &mut fan_scratch);
                if fan_scratch.is_empty() {
                    continue;
                }
                let draw_tiles = tiles.map(|t| DrawTiles {
                    table: t.table,
                    base: t.base,
                    max_level: t.max_level,
                });
                let template = RetrievedTriangleDraw {
                    vertices: [NeutralTriangleVertex {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                        texcoord: [0.0, 0.0],
                        color: [1.0; 4],
                    }; 3],
                    source: TriangleSource::RawTriangle,
                    viewport: None,
                    other_mode: *other_mode,
                    combine_params: *combine_params,
                    tile_binding: *tile_binding,
                    blend_color: *blend_color,
                    env_color: *env_color,
                    prim_color: *prim_color,
                    fog_color: *fog_color,
                    scissor: Some(expanded_scissor),
                    prim_depth: *prim_depth,
                    combiner_constants: *combiner_constants,
                };
                for &verts in &fan_scratch {
                    append_triangle_draw(
                        &mut out,
                        wide_guest,
                        scale,
                        sprite_filter,
                        fidelity,
                        max_anisotropy,
                        &template,
                        **tmem,
                        draw_tiles.as_ref(),
                        Some(verts),
                        None,
                    );
                }
            }
            WidescreenReplayOp::OrthoGbiTriangle {
                tri,
                other_mode,
                combine_params,
                tile_binding,
                blend_color,
                env_color,
                prim_color,
                fog_color,
                scissor,
                prim_depth,
                combiner_constants,
                tmem,
                tiles,
            } => {
                let policy = non3d_policies[op_idx];
                let Some(verts) = project_ortho_gbi_raster_verts(tri, layout, policy) else {
                    continue;
                };
                let expand_h = matches!(policy, Non3dWidenPolicy::ScaleHorizontalSpan { .. });
                let expanded_scissor = expand_scissor_for_widescreen(*scissor, layout, expand_h);
                let draw_tiles = tiles.map(|t| DrawTiles {
                    table: t.table,
                    base: t.base,
                    max_level: t.max_level,
                });
                let template = RetrievedTriangleDraw {
                    vertices: [NeutralTriangleVertex {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                        texcoord: [0.0, 0.0],
                        color: [1.0; 4],
                    }; 3],
                    source: TriangleSource::RawTriangle,
                    viewport: None,
                    other_mode: *other_mode,
                    combine_params: *combine_params,
                    tile_binding: *tile_binding,
                    blend_color: *blend_color,
                    env_color: *env_color,
                    prim_color: *prim_color,
                    fog_color: *fog_color,
                    scissor: Some(expanded_scissor),
                    prim_depth: *prim_depth,
                    combiner_constants: *combiner_constants,
                };
                append_triangle_draw(
                    &mut out,
                    wide_guest,
                    scale,
                    sprite_filter,
                    fidelity,
                    max_anisotropy,
                    &template,
                    **tmem,
                    draw_tiles.as_ref(),
                    Some(verts),
                    None,
                );
            }
            WidescreenReplayOp::Non3dDraw {
                retrieved,
                tmem,
                tiles,
            } => {
                let transformed = transform_non3d_draw(retrieved, layout, non3d_policies[op_idx]);
                let draw_tiles = tiles.map(|t| DrawTiles {
                    table: t.table,
                    base: t.base,
                    max_level: t.max_level,
                });
                append_triangle_draw(
                    &mut out,
                    wide_guest,
                    scale,
                    sprite_filter,
                    fidelity,
                    max_anisotropy,
                    &transformed,
                    **tmem,
                    draw_tiles.as_ref(),
                    None,
                    None,
                );
            }
        }
    }
    out
}

fn full_target_scissor(key: ColorTargetKey) -> RdpScissorRect {
    let lrx = u16::try_from(key.extent().width().saturating_mul(4)).unwrap_or(0xfff);
    let lry = u16::try_from(key.extent().height().saturating_mul(4)).unwrap_or(0xfff);
    RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, lrx, lry)
}

fn snapshot_tile_table(state: &RdpState) -> [TileBindingParams; 8] {
    core::array::from_fn(|idx| {
        let Some(tile_idx) = TileIndex::try_new(idx as u8).ok() else {
            return TileBindingParams::unbound();
        };
        let tile = state.tmem().tile(tile_idx);
        match (tile.descriptor(), tile.size()) {
            (Some(desc), Some(size)) => TileBindingParams::bound(desc, size),
            _ => TileBindingParams::unbound(),
        }
    })
}

fn resolve_fill_rect(
    fill: FillRectangle,
    scissor: RdpScissorRect,
    whole: HleReplayRect,
) -> Option<HleReplayRect> {
    let PrimitiveClip::Visible(pixels) = resolve_fill_pixel_rectangle(
        fill.upper_left_x(),
        fill.upper_left_y(),
        fill.lower_right_x(),
        fill.lower_right_y(),
    ) else {
        return None;
    };
    let x0 = pixels.x0().max(scissor.first_column()).max(whole.x0);
    let y0 = pixels
        .y0()
        .max(u32::from(scissor.upper_left_y()).div_ceil(4))
        .max(whole.y0);
    let x1 = (pixels.x1() + 1).min(scissor.column_limit()).min(whole.x1);
    let y1 = (pixels.y1() + 1)
        .min(u32::from(scissor.lower_right_y()).div_ceil(4))
        .min(whole.y1);
    let rect = HleReplayRect { x0, y0, x1, y1 };
    (!rect.is_empty()).then_some(rect)
}

fn uniform_fill_rgba(format: ColorTargetFormat, fill: FillColor) -> Option<[u8; 4]> {
    match format {
        ColorTargetFormat::Rgba16 => {
            let hi = (fill.value() >> 16) as u16;
            let lo = fill.value() as u16;
            (hi == lo).then(|| fn64_render::presented_rgba5551_to_rgba8888(hi))
        }
        ColorTargetFormat::Rgba32 => Some(fill.value().to_be_bytes()),
        ColorTargetFormat::Index8 => {
            let [a, b, c, d] = fill.value().to_be_bytes();
            (a == b && b == c && c == d).then_some([a, a, a, 255])
        }
    }
}

fn decode_z_clear_norm(raw_u16: u16) -> f32 {
    let working = crate::depth_mode::decode_z(raw_u16 >> 2);
    if working >= 0x3_ffff {
        1.0
    } else {
        working as f32 / 262_144.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_render_ir::Vec4;

    #[test]
    fn expanded_width_and_inference_roundtrip_standard_n64_resolutions() {
        assert_eq!(
            PresentationWidescreenMode::Classic.expanded_width(320),
            (0, 320)
        );
        assert_eq!(
            PresentationWidescreenMode::Wide16x9.expanded_width(320),
            (53, 426)
        );
        assert_eq!(
            PresentationWidescreenMode::Ultra21x9.expanded_width(320),
            (120, 560)
        );

        assert_eq!(
            PresentationWidescreenMode::Wide16x9.expanded_width(480),
            (80, 640)
        );
        assert_eq!(
            PresentationWidescreenMode::Ultra21x9.expanded_width(480),
            (180, 840)
        );

        for width in [256u32, 320, 480, 640] {
            for scale in [2u32, 4] {
                for mode in PresentationWidescreenMode::ALL {
                    let (_, expanded) = mode.expanded_width(width);
                    assert_eq!(
                        PresentationWidescreenMode::infer_from_geometry_width(
                            width,
                            scale,
                            expanded * scale
                        ),
                        mode
                    );
                }
            }
        }
    }

    #[test]
    fn projection_classifier_distinguishes_perspective_from_orthographic_and_2d() {
        // Pure N64 row-vector perspective matrix (column 3 = [0, 0, -1, 0]).
        let pure_persp_row = [
            [1.3, 0.0, 0.0, 0.0],
            [0.0, 1.732, 0.0, 0.0],
            [0.0, 0.0, -1.02, -1.0],
            [0.0, 0.0, -2.02, 0.0],
        ];
        assert_eq!(
            classify_row_vector_projection(pure_persp_row),
            WidescreenProjectionClass::Perspective
        );

        // Equivalent column-vector perspective matrix (`m[3][2] = -1, m[3][3] = 0`).
        let pure_persp_col = IrMat4::from_rows([
            Vec4::new(1.3, 0.0, 0.0, 0.0),
            Vec4::new(0.0, 1.732, 0.0, 0.0),
            Vec4::new(0.0, 0.0, -1.02, -2.02),
            Vec4::new(0.0, 0.0, -1.0, 0.0),
        ]);
        assert_eq!(
            classify_column_vector_projection(pure_persp_col),
            WidescreenProjectionClass::Perspective
        );

        // Combined V * P (yawed camera lookAt multiplied on projection stack).
        let combined_vp_row = [
            [0.9, 0.0, 0.7, -0.707],
            [0.0, 1.732, 0.0, 0.0],
            [-0.9, 0.0, 0.7, -0.707],
            [0.0, 0.0, -5.0, 10.0],
        ];
        assert_eq!(
            classify_row_vector_projection(combined_vp_row),
            WidescreenProjectionClass::Perspective
        );

        // Identity matrix -> OrthographicOr2d.
        let identity = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        assert_eq!(
            classify_row_vector_projection(identity),
            WidescreenProjectionClass::OrthographicOr2d
        );

        // Standard N64 `guOrtho` matrix (column 3 = [0, 0, 0, 1]).
        let ortho_row = [
            [2.0 / 320.0, 0.0, 0.0, 0.0],
            [0.0, -2.0 / 240.0, 0.0, 0.0],
            [0.0, 0.0, -0.01, 0.0],
            [-1.0, 1.0, 0.0, 1.0],
        ];
        assert_eq!(
            classify_row_vector_projection(ortho_row),
            WidescreenProjectionClass::OrthographicOr2d
        );

        // Non-finite matrix -> OrthographicOr2d (never widens NaN/Inf).
        let mut nan_mat = pure_persp_row;
        nan_mat[0][0] = f32::NAN;
        assert_eq!(
            classify_row_vector_projection(nan_mat),
            WidescreenProjectionClass::OrthographicOr2d
        );
    }

    #[test]
    fn widened_clip_projects_wing_triangle_without_horizontal_stretch() {
        let layout_16_9 =
            WidescreenCanvasLayout::new(PresentationWidescreenMode::Wide16x9, 320, 240);
        let layout_21_9 =
            WidescreenCanvasLayout::new(PresentationWidescreenMode::Ultra21x9, 320, 240);

        // Triangle sitting entirely in the extended right wing (`ndc_x in [1.05, 1.25]`),
        // which guest 4:3 FRUSTRATIO_1 trivially rejects.
        let make_tri = |x0: f32, x1: f32, x2: f32| WidescreenGbiTriangle {
            rdp_word_start: 0,
            rdp_word_end: 0,
            verts: [
                WidescreenSourceVertex {
                    clip: [x0, 0.25, 0.0, 1.0],
                    s_texel_q5: 0.0,
                    t_texel_q5: 0.0,
                    rgba: [255.0, 64.0, 32.0, 255.0],
                },
                WidescreenSourceVertex {
                    clip: [x1, -0.25, 0.0, 1.0],
                    s_texel_q5: 0.0,
                    t_texel_q5: 0.0,
                    rgba: [255.0, 64.0, 32.0, 255.0],
                },
                WidescreenSourceVertex {
                    clip: [x2, -0.25, 0.0, 1.0],
                    s_texel_q5: 0.0,
                    t_texel_q5: 0.0,
                    rgba: [255.0, 64.0, 32.0, 255.0],
                },
            ],
            flat_rgba: None,
            viewport: WidescreenViewport {
                sx: 160.0,
                sy: 120.0,
                sz: 511.0,
                tx: 160.0,
                ty: 120.0,
                tz: 511.0,
            },
            projection_class: WidescreenProjectionClass::Perspective,
            fog: FogFactor::default(),
            fog_enabled: false,
            cull_front: false,
            cull_back: false,
            shaded: true,
            textured: false,
            texture_perspective: true,
            tile: 0,
            max_level: 0,
            texture_scale: [1.0, 1.0],
        };

        // 4:3 Classic rejects the right-wing triangle (`ndc_x > 1.0`).
        let layout_4_3 = WidescreenCanvasLayout::new(PresentationWidescreenMode::Classic, 320, 240);
        let wing_tri = make_tri(1.15, 1.05, 1.25);
        assert!(widen_clip_and_project_triangle(&wing_tri, layout_4_3, true).is_empty());

        // 16:9 Wide admits it cleanly inside the right wing (`x > pad_left + 320 = 373`),
        // with width `(1.25 - 1.05) * 160 = 32.0` px (exact unstretched 1:1 scale!).
        let tris_16_9 = widen_clip_and_project_triangle(&wing_tri, layout_16_9, true);
        assert_eq!(tris_16_9.len(), 1);
        let xs_16_9: Vec<f32> = tris_16_9[0].iter().map(|v| v.position[0]).collect();
        assert!(
            xs_16_9.iter().all(|&x| x > 373.0 && x < 426.0),
            "{xs_16_9:?}"
        );
        let width_16_9 = xs_16_9[2] - xs_16_9[1];
        assert!(
            (width_16_9 - 32.0).abs() < 1e-4,
            "expected 32.0 px, got {width_16_9}"
        );

        // Far-right triangle (`ndc_x in [1.45, 1.65]`) is outside 16:9 (`1.33125`)
        // but visible in 21:9 Ultra (`1.75`) with the exact same 32.0 px width!
        let ultra_wing_tri = make_tri(1.55, 1.45, 1.65);
        assert!(widen_clip_and_project_triangle(&ultra_wing_tri, layout_16_9, true).is_empty());
        let tris_21_9 = widen_clip_and_project_triangle(&ultra_wing_tri, layout_21_9, true);
        assert_eq!(tris_21_9.len(), 1);
        let xs_21_9: Vec<f32> = tris_21_9[0].iter().map(|v| v.position[0]).collect();
        assert!(
            xs_21_9.iter().all(|&x| x > 440.0 && x < 560.0),
            "{xs_21_9:?}"
        );
        let width_21_9 = xs_21_9[2] - xs_21_9[1];
        assert!(
            (width_21_9 - 32.0).abs() < 1e-4,
            "expected 32.0 px, got {width_21_9}"
        );
    }

    #[test]
    fn scissor_expands_for_full_width_3d_and_centers_for_2d_hud() {
        let layout = WidescreenCanvasLayout::new(PresentationWidescreenMode::Wide16x9, 320, 240);
        let full_4_3 = RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 320 * 4, 240 * 4);
        let expanded = expand_scissor_for_widescreen(full_4_3, layout, true);
        assert_eq!(expanded.upper_left_x(), 0);
        assert_eq!(expanded.lower_right_x(), 426 * 4);
        assert_eq!(expanded.upper_left_y(), 0);
        assert_eq!(expanded.lower_right_y(), 240 * 4);

        // 2D HUD scissor stays anchored inside the centered 4:3 safe area.
        let hud = RdpScissorRect::from_wire_quarter_pixels(0, 16 * 4, 8 * 4, 120 * 4, 32 * 4);
        let centered = expand_scissor_for_widescreen(hud, layout, false);
        assert_eq!(centered.upper_left_x(), (16 + 53) * 4);
        assert_eq!(centered.lower_right_x(), (120 + 53) * 4);
        assert_eq!(centered.upper_left_y(), 8 * 4);
        assert_eq!(centered.lower_right_y(), 32 * 4);
    }

    #[test]
    fn store_appends_unpresented_same_frame_hud_and_drops_stale_3d_after_present() {
        use fn64_render_ir::PhysicalAddress;

        let key = ColorTargetKey::try_new(
            PhysicalAddress::try_new(0x0010_0000).expect("valid phys addr"),
            crate::ColorTargetExtent::try_new(320, 240).expect("valid extent"),
            crate::ColorTargetFormat::Rgba16,
        )
        .expect("valid target key");
        let bytes = Arc::new(vec![0u8; 320 * 240 * 2]);
        let dummy_rect_op = |rgba: [u8; 4]| WidescreenReplayOp::ColorFill {
            rect: HleReplayRect {
                x0: 8,
                y0: 8,
                x1: 24,
                y1: 24,
            },
            rgba,
            is_full_clear: false,
        };
        let make_pass = |clear_rgba: Option<[u8; 4]>,
                         has_perspective_3d: bool,
                         ops: Vec<WidescreenReplayOp>| {
            PendingWidescreenPass {
                target_key: key,
                active_range: key.range(),
                touched_ranges: vec![key.range()],
                replay_pass: WidescreenReplayPass {
                    clear_rgba,
                    ops,
                    has_perspective_3d,
                    complete: true,
                },
            }
        };

        // (a) Same-frame 3D + unpresented pure-2D HUD overlay appends cleanly.
        let mut store = HleWidescreenStore::new();
        let pass_3d = make_pass(Some([0, 0, 0, 255]), true, vec![dummy_rect_op([255, 0, 0, 255])]);
        store.publish_committed(pass_3d, Arc::clone(&bytes));

        let same_frame_hud = make_pass(None, false, vec![dummy_rect_op([0, 255, 0, 255])]);
        assert!(
            store.can_append_overlay(&same_frame_hud),
            "unpresented 3D pass must accept same-frame non-clearing HUD overlay"
        );
        store.publish_committed(same_frame_hud, Arc::clone(&bytes));

        // VI presentation serves the merged 2-op pass and marks it presented.
        let served = store
            .committed_pass_for_origin(0x0010_0000, |_| true)
            .expect("merged 3D + HUD pass must be served");
        assert_eq!(served.replay_pass.ops.len(), 2);

        // Repeat VI scanout of the same presented framebuffer (e.g. 30 fps hold)
        // continues serving cleanly until the framebuffer is overwritten.
        let served_again = store
            .committed_pass_for_origin(0x0010_0000, |_| true)
            .expect("repeat VI field on presented framebuffer must still serve");
        assert_eq!(served_again.replay_pass.ops.len(), 2);

        // (b) Subsequent non-clearing pure-2D frame on the already-presented
        // target MUST NOT append and MUST drop the stale 3D pass cleanly.
        let next_frame_pure_2d = make_pass(None, false, vec![dummy_rect_op([0, 0, 255, 255])]);
        assert!(
            !store.can_append_overlay(&next_frame_pure_2d),
            "presented 3D pass must refuse cross-frame pure-2D append"
        );
        store.publish_committed(next_frame_pure_2d, Arc::clone(&bytes));
        assert!(
            store.committed_pass_for_origin(0x0010_0000, |_| true).is_none(),
            "stale 3D pass must be dropped rather than retained in side wings"
        );
        assert!(store.is_empty());
    }

    #[test]
    fn store_active_range_keeps_triple_buffered_targets_and_shared_z_isolated() {
        use fn64_render_ir::PhysicalAddress;

        // Triple-buffered targets where FB0 has an inflated historical height
        // (320x720 = 460,800 bytes spanning FB0+FB1+FB2), while its active
        // drawn rows are only 240 rows (153,600 bytes).
        let fb0_key = ColorTargetKey::try_new(
            PhysicalAddress::try_new(0x0010_0000).unwrap(),
            crate::ColorTargetExtent::try_new(320, 720).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let fb1_key = ColorTargetKey::try_new(
            PhysicalAddress::try_new(0x0012_5800).unwrap(),
            crate::ColorTargetExtent::try_new(320, 240).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let z_range = fb0_key
            .address()
            .layout()
            .range(0x0008_0000, 0x0008_0000 + 320 * 240 * 2)
            .unwrap();
        let fb0_active = fb0_key
            .address()
            .layout()
            .range(0x0010_0000, 0x0010_0000 + 320 * 240 * 2)
            .unwrap();
        let bytes_large = Arc::new(vec![0u8; 320 * 720 * 2]);
        let bytes_small = Arc::new(vec![0u8; 320 * 240 * 2]);

        let mut store = HleWidescreenStore::new();
        store.publish_committed(
            PendingWidescreenPass {
                target_key: fb0_key,
                active_range: fb0_active,
                touched_ranges: vec![fb0_key.range(), z_range],
                replay_pass: WidescreenReplayPass {
                    clear_rgba: Some([0, 0, 0, 255]),
                    ops: Vec::new(),
                    has_perspective_3d: true,
                    complete: true,
                },
            },
            Arc::clone(&bytes_large),
        );
        store.publish_committed(
            PendingWidescreenPass {
                target_key: fb1_key,
                active_range: fb1_key.range(),
                touched_ranges: vec![fb1_key.range(), z_range],
                replay_pass: WidescreenReplayPass {
                    clear_rgba: Some([0, 0, 0, 255]),
                    ops: Vec::new(),
                    has_perspective_3d: true,
                    complete: true,
                },
            },
            Arc::clone(&bytes_small),
        );

        // Publishing FB1 (and writing shared Z) MUST NOT evict FB0, and FB0's
        // inflated 320x720 key MUST NOT match FB1's VI origin.
        let p0 = store
            .committed_pass_for_origin(0x0010_0000, |_| true)
            .expect("FB0 must remain resident after FB1 + shared Z commit");
        assert_eq!(p0.target_key, fb0_key);
        let p1 = store
            .committed_pass_for_origin(0x0012_5800, |_| true)
            .expect("FB1 must resolve to its own pass");
        assert_eq!(p1.target_key, fb1_key);

        // Shared Z-buffer invalidation must leave both color passes resident.
        store.invalidate_overlapping_range(z_range);
        assert!(store.committed_pass_for_origin(0x0010_0000, |_| true).is_some());
        assert!(store.committed_pass_for_origin(0x0012_5800, |_| true).is_some());

        // Writing FB1's active color range evicts ONLY FB1, leaving FB0 intact.
        store.invalidate_overlapping_range(fb1_key.range());
        assert!(store.committed_pass_for_origin(0x0010_0000, |_| true).is_some());
        assert!(store.committed_pass_for_origin(0x0012_5800, |_| true).is_none());
    }

    #[test]
    fn ortho_gbi_skybox_widening_preserves_exact_shared_edges_and_rejects_sparse_sprites() {
        let layout = WidescreenCanvasLayout::new(PresentationWidescreenMode::Wide16x9, 320, 240);
        let vp = WidescreenViewport {
            sx: 160.0,
            sy: 120.0,
            sz: 511.0,
            tx: 160.0,
            ty: 120.0,
            tz: 511.0,
        };
        let to_clip = |sx: f32, sy: f32| WidescreenSourceVertex {
            clip: [(sx - vp.tx) / vp.sx, (vp.ty - sy) / vp.sy, 0.0, 1.0],
            s_texel_q5: sx * 32.0,
            t_texel_q5: sy * 32.0,
            rgba: [255.0; 4],
        };
        let zero_tmem = Arc::new(TmemGpuProjection {
            bytes: [0; fn64_render_ir::TMEM_BYTES as usize],
            validity_words: [0; crate::tmem::TMEM_VALIDITY_WORDS],
        });
        let make_ortho_op = |p0: [f32; 2], p1: [f32; 2], p2: [f32; 2]| {
            WidescreenReplayOp::OrthoGbiTriangle {
                tri: WidescreenGbiTriangle {
                    rdp_word_start: 0,
                    rdp_word_end: 8,
                    verts: [
                        to_clip(p0[0], p0[1]),
                        to_clip(p1[0], p1[1]),
                        to_clip(p2[0], p2[1]),
                    ],
                    flat_rgba: None,
                    viewport: vp,
                    projection_class: WidescreenProjectionClass::OrthographicOr2d,
                    fog: FogFactor::default(),
                    fog_enabled: false,
                    cull_front: false,
                    cull_back: false,
                    shaded: true,
                    textured: true,
                    texture_perspective: false,
                    tile: 0,
                    max_level: 0,
                    texture_scale: [1.0, 1.0],
                },
                other_mode: OtherMode::from_wire(0, 0),
                combine_params: CombineParams::from_wire(0, 0),
                tile_binding: TileBindingParams::unbound(),
                blend_color: Color4::from_wire(0),
                env_color: Color4::from_wire(0),
                prim_color: PrimColor::from_wire(0, 0),
                fog_color: Color4::from_wire(0),
                scissor: RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 320 * 4, 240 * 4),
                prim_depth: None,
                combiner_constants: CombinerConstantRegisters {
                    convert: None,
                    key_r: None,
                    key_gb: None,
                },
                tmem: Arc::clone(&zero_tmem),
                tiles: None,
            }
        };

        // 2x1 tiled skybox overhanging [-20, 340] x [-10, 250] (4 triangles):
        // clipped on-screen coverage is 100% of [0, 320] x [0, 240].
        let sky_ops = vec![
            make_ortho_op([-20.0, -10.0], [160.0, -10.0], [-20.0, 250.0]),
            make_ortho_op([160.0, -10.0], [160.0, 250.0], [-20.0, 250.0]),
            make_ortho_op([160.0, -10.0], [340.0, -10.0], [160.0, 250.0]),
            make_ortho_op([340.0, -10.0], [340.0, 250.0], [160.0, 250.0]),
        ];
        let policies = classify_non3d_widening(&sky_ops, layout);
        assert_eq!(
            policies,
            vec![
                Non3dWidenPolicy::ScaleHorizontalSpan {
                    src_left: 0.0,
                    src_right: 320.0,
                };
                4
            ]
        );
        // Shared corner vertex `(160.0, -10.0)` and `(160.0, 250.0)` across
        // adjacent tiles must project to bit-identical IEEE-754 coordinates.
        let WidescreenReplayOp::OrthoGbiTriangle { tri: t1, .. } = &sky_ops[1] else {
            unreachable!()
        };
        let WidescreenReplayOp::OrthoGbiTriangle { tri: t2, .. } = &sky_ops[2] else {
            unreachable!()
        };
        let rv1 = project_ortho_gbi_raster_verts(t1, layout, policies[1]).unwrap();
        let rv2 = project_ortho_gbi_raster_verts(t2, layout, policies[2]).unwrap();
        assert_eq!(rv1[0].position[0].to_bits(), rv2[0].position[0].to_bits());
        assert_eq!(rv1[1].position[0].to_bits(), rv2[2].position[0].to_bits());

        // Sparse overhanging corner sprites (left edge + right edge, < 75%
        // on-screen area) MUST stay centered, never stretched as a skybox!
        let sparse_ops = vec![
            make_ortho_op([-40.0, 0.0], [20.0, 0.0], [-40.0, 240.0]),
            make_ortho_op([300.0, 0.0], [360.0, 0.0], [360.0, 240.0]),
        ];
        assert_eq!(
            classify_non3d_widening(&sparse_ops, layout),
            vec![Non3dWidenPolicy::Center; 2]
        );
    }

    #[test]
    fn overlay_extension_evicts_overlapping_sibling_framebuffer() {
        use fn64_render_ir::PhysicalAddress;

        let fb_a = ColorTargetKey::try_new(
            PhysicalAddress::try_new(0x0010_0000).unwrap(),
            crate::ColorTargetExtent::try_new(320, 480).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let fb_b = ColorTargetKey::try_new(
            PhysicalAddress::try_new(0x0012_5800).unwrap(),
            crate::ColorTargetExtent::try_new(320, 240).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let fb_a_initial = fb_a
            .address()
            .layout()
            .range(0x0010_0000, 0x0012_5800)
            .unwrap();
        let fb_a_extended = fb_a
            .address()
            .layout()
            .range(0x0010_0000, 0x0014_b000)
            .unwrap();
        let bytes_a = Arc::new(vec![0u8; 320 * 480 * 2]);
        let bytes_b = Arc::new(vec![0u8; 320 * 240 * 2]);

        let mut store = HleWidescreenStore::new();
        // Publish FB A (rows 0..240) and adjacent FB B (0x125800..0x14b000).
        store.publish_committed(
            PendingWidescreenPass {
                target_key: fb_a,
                active_range: fb_a_initial,
                touched_ranges: Vec::new(),
                replay_pass: WidescreenReplayPass {
                    clear_rgba: Some([0, 0, 0, 255]),
                    ops: Vec::new(),
                    has_perspective_3d: true,
                    complete: true,
                },
            },
            Arc::clone(&bytes_a),
        );
        store.publish_committed(
            PendingWidescreenPass {
                target_key: fb_b,
                active_range: fb_b.range(),
                touched_ranges: Vec::new(),
                replay_pass: WidescreenReplayPass {
                    clear_rgba: Some([0, 0, 0, 255]),
                    ops: Vec::new(),
                    has_perspective_3d: true,
                    complete: true,
                },
            },
            Arc::clone(&bytes_b),
        );

        // Append an unpresented overlay onto FB A whose active height extends
        // into FB B's address range: FB B MUST be evicted so it cannot win VI.
        store.publish_committed(
            PendingWidescreenPass {
                target_key: fb_a,
                active_range: fb_a_extended,
                touched_ranges: Vec::new(),
                replay_pass: WidescreenReplayPass {
                    clear_rgba: None,
                    ops: vec![WidescreenReplayOp::ColorFill {
                        rect: HleReplayRect {
                            x0: 0,
                            y0: 240,
                            x1: 320,
                            y1: 480,
                        },
                        rgba: [255, 0, 0, 255],
                        is_full_clear: false,
                    }],
                    has_perspective_3d: false,
                    complete: true,
                },
            },
            Arc::clone(&bytes_a),
        );

        let served_b_origin = store
            .committed_pass_for_origin(0x0012_5800, |_| true)
            .expect("FB A extended range now owns 0x0012_5800");
        assert_eq!(
            served_b_origin.target_key, fb_a,
            "stale sibling FB B must be evicted when FB A's overlay extends over it"
        );
    }

    #[test]
    fn tile_wrap_unshifted_period_preserves_phase_across_tile_shifts() {
        // mask = 4 -> 16 shifted texels (32 when mirrored).
        assert_eq!(tile_wrap_unshifted_period(4, 0, 0), 16.0);
        assert_eq!(tile_wrap_unshifted_period(4, 0, 1), 32.0);
        // Right shift by 2 (`u_shifted = u / 4`): unshifted period must be 4x larger!
        assert_eq!(tile_wrap_unshifted_period(4, 2, 0), 64.0);
        assert_eq!(tile_wrap_unshifted_period(4, 2, 1), 128.0);
        // Left shift by 2 (`shift = 14`, `u_shifted = u * 4`): unshifted period is 1/4!
        assert_eq!(tile_wrap_unshifted_period(4, 14, 0), 4.0);
        assert_eq!(tile_wrap_unshifted_period(4, 14, 1), 8.0);
        // Verify exact shifted-space phase congruence for every shift 0..=15.
        for mirror in [0u32, 1] {
            let shifted_period = (16 * (1 + mirror)) as f64;
            for shift in 0u32..=15 {
                let p = tile_wrap_unshifted_period(4, shift, mirror) as f64;
                let shifted_delta = match shift {
                    0 => p,
                    1..=10 => p / (1u64 << shift) as f64,
                    11..=15 => p * (1u64 << (16 - shift)) as f64,
                    _ => unreachable!(),
                };
                assert!(
                    (shifted_delta - shifted_period).abs() < 1e-9,
                    "shift={shift} mirror={mirror}: shifted_delta={shifted_delta} != {shifted_period}"
                );
            }
        }
    }
}

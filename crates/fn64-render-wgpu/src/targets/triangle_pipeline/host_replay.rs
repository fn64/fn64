//! Pipelines and pass encoding for the host-resolution replay.
//!
//! A replay draws an ordered slice of a target history in one render pass: scissor and
//! depth mode are per-draw state, and `presentation_host_fragment.wgsl`
//! reduces every blender program to one fixed-function blend, so no draw
//! needs a snapshot of the attachment or a pass of its own.

use super::fixture_upload::FixtureLayout;
use super::presentation::rect_presentation_uv_bounds;
use super::submit::{FixtureRunTargets, HdBindGroups};
use super::{RasterVertex, TriangleFixture, TrianglePipelineRenderer, COLOR_FORMAT, DEPTH_FORMAT};
use crate::blend::BlendColorInput;
use crate::device::pass_timing::{GpuPass, TimedEncoder};
use crate::pipeline_timing::PipelineDevice;
use crate::state::DepthMode;
use crate::tmem::TileBindingParams;

pub(crate) const HOST_WORDS: usize = 16 + 8 * 20;
pub(super) const HOST_BLOCK_BYTES: u64 = HOST_WORDS as u64 * 4;
/// Mirrors the flag bits in `production/presentation_geometry/host_draw.rs`.
const HOST_FLAG_TWO_CYCLE: u32 = 1 << 0;
const HOST_FLAG_COPY: u32 = 1 << 1;
const HOST_FLAG_LOD_TILES: u32 = 1 << 2;
const HOST_FLAG_TEXEL0: u32 = 1 << 3;
const HOST_FLAG_TEXEL1: u32 = 1 << 4;
const HOST_FLAG_FORCE_BLEND: u32 = 1 << 5;
const HOST_FLAG_ALPHA_COMPARE: u32 = 1 << 6;
const HOST_FLAG_SOLID: u32 = 1 << 8;
const HOST_FLAG_KEEP_COLOR: u32 = 1 << 9;
const HOST_FLAG_COVERAGE_TIMES_ALPHA: u32 = 1 << 10;
const HOST_FLAG_LOD: u32 = 1 << 13;
const HOST_FLAG_DETAIL: u32 = 1 << 14;
const HOST_TEX_FILTER_BILINEAR: u32 = 2;
const HOST_TILE_TABLE: usize = 16;
const HOST_TILE_WORDS: usize = 20;
const TILE_WORD_BOUND: usize = 14;
const TILE_WORD_FORMAT: usize = 15;
const TILE_WORD_PIXEL_SIZE: usize = 16;
const TILE_WORD_LUT_MODE: usize = 18;

fn host_tile_format_supported_for_bilinear(format: u32, pixel_size: u32, lut_mode: u32) -> bool {
    if lut_mode == 0 {
        format != 1 && format <= 4 && !(pixel_size == 3 && format != 0)
    } else {
        pixel_size != 3
    }
}

fn host_tile_guaranteed_ok(
    words: &[u32; HOST_WORDS],
    tile_index: u32,
    check_bilinear_format: bool,
) -> bool {
    let at = HOST_TILE_TABLE + ((tile_index & 7) as usize) * HOST_TILE_WORDS;
    if words[at + TILE_WORD_BOUND] == 0 {
        return false;
    }
    if check_bilinear_format {
        return host_tile_format_supported_for_bilinear(
            words[at + TILE_WORD_FORMAT],
            words[at + TILE_WORD_PIXEL_SIZE],
            words[at + TILE_WORD_LUT_MODE],
        );
    }
    true
}

/// How one replayed draw tests depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostDepthCompare {
    Always,
    /// Opaque and interpenetrating surfaces accept a correlated depth.
    Nearer,
    /// Translucent surfaces must be strictly in front.
    InFront,
    /// Decals lie on the surface they mark. A bias toward the viewer stands
    /// in for the RDP's DeltaZ correlation.
    Decal,
}

impl HostDepthCompare {
    pub(crate) const fn of(mode: DepthMode) -> Self {
        match mode {
            DepthMode::Opaque | DepthMode::Interpenetrating => Self::Nearer,
            DepthMode::Translucent => Self::InFront,
            DepthMode::Decal => Self::Decal,
        }
    }

    const ALL: [Self; 4] = [Self::Always, Self::Nearer, Self::InFront, Self::Decal];

    const fn function(self) -> wgpu::CompareFunction {
        match self {
            Self::Always => wgpu::CompareFunction::Always,
            Self::Nearer | Self::Decal => wgpu::CompareFunction::LessEqual,
            Self::InFront => wgpu::CompareFunction::Less,
        }
    }

    fn bias(self) -> wgpu::DepthBiasState {
        match self {
            // Four steps of the RDP's 18-bit depth, in `Depth32Float` units
            // at the far half of the range, plus the surface's own slope.
            Self::Decal => wgpu::DepthBiasState {
                constant: -256,
                slope_scale: -2.0,
                clamp: 0.0,
            },
            _ => wgpu::DepthBiasState::default(),
        }
    }
}

/// The per-draw state a [`TriangleFixture`] cannot carry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HostDrawState {
    /// `x, y, width, height` in attachment pixels, inside the attachment.
    pub(crate) scissor: [u32; 4],
    pub(crate) compare: HostDepthCompare,
    pub(crate) depth_write: bool,
    /// Additional sub-triangles (beyond `TriangleFixture::vertices`) when an
    /// RDP `RawTriangle` tessellates into 2..=4 exact trapezoid triangles.
    pub(crate) extra_triangle_count: u8,
    pub(crate) extra_triangles: [[RasterVertex; 3]; 3],
    /// Optional presentation-only tile binding override (e.g. clamping an
    /// unreached trailing texel at `scale > 1`) while keeping
    /// `TriangleFixture::tile_binding` untouched for HD texture hashing/dumping.
    pub(crate) tile_binding_override: Option<TileBindingParams>,
    /// The block `presentation_host_fragment.wgsl` reads.
    pub(crate) words: [u32; HOST_WORDS],
}

pub(crate) const EMPTY_EXTRA_TRIANGLES: [[RasterVertex; 3]; 3] = [[RasterVertex {
    position: [0.0; 4],
    uv: [0.0; 2],
    color: [0.0; 4],
}; 3]; 3];

/// True iff two consecutive non-rect host draws share 100% identical GPU
/// pipeline, scissor, uniform, tile, host-block, and TMEM state and can
/// therefore be merged into one multi-triangle vertex draw call with
/// bit-identical output.
///
/// Exhaustive destructuring on both `TriangleFixture` and `HostDrawState`
/// ensures any future state field must be accounted for at compile time.
pub(super) fn can_batch_host_draws(
    a: &TriangleFixture,
    sa: &HostDrawState,
    b: &TriangleFixture,
    sb: &HostDrawState,
) -> bool {
    let TriangleFixture {
        vertices: _,
        raster_params: a_raster,
        combine_params: a_combine,
        extent: a_extent,
        tmem: a_tmem,
        tile_binding: a_tile,
        point_sampling: a_point,
        alpha_compare_mode: a_alpha_cmp,
        blend_color: a_blend_color,
        env_color: a_env,
        prim_color: a_prim,
        blend_params: a_blend,
        depth_compare_enabled: a_depth_cmp,
        depth_update_enabled: a_depth_upd,
        coverage_destination: a_cov_dst,
        image_read_enabled: a_img_read,
        force_blend: a_force_blend,
        antialias_enabled: a_aa,
        coverage_times_alpha: a_cov_alpha,
        alpha_coverage_select: a_alpha_cov,
        is_rect: a_rect,
        sprite_filter: a_sprite,
    } = a;
    let TriangleFixture {
        vertices: _,
        raster_params: b_raster,
        combine_params: b_combine,
        extent: b_extent,
        tmem: b_tmem,
        tile_binding: b_tile,
        point_sampling: b_point,
        alpha_compare_mode: b_alpha_cmp,
        blend_color: b_blend_color,
        env_color: b_env,
        prim_color: b_prim,
        blend_params: b_blend,
        depth_compare_enabled: b_depth_cmp,
        depth_update_enabled: b_depth_upd,
        coverage_destination: b_cov_dst,
        image_read_enabled: b_img_read,
        force_blend: b_force_blend,
        antialias_enabled: b_aa,
        coverage_times_alpha: b_cov_alpha,
        alpha_coverage_select: b_alpha_cov,
        is_rect: b_rect,
        sprite_filter: b_sprite,
    } = b;
    let HostDrawState {
        scissor: sa_scissor,
        compare: sa_compare,
        depth_write: sa_depth_write,
        extra_triangle_count: _,
        extra_triangles: _,
        tile_binding_override: sa_tile_override,
        words: sa_words,
    } = sa;
    let HostDrawState {
        scissor: sb_scissor,
        compare: sb_compare,
        depth_write: sb_depth_write,
        extra_triangle_count: _,
        extra_triangles: _,
        tile_binding_override: sb_tile_override,
        words: sb_words,
    } = sb;
    // `TextureRectangle` draws carry per-rect presentation UV bounds derived
    // from their vertices. Merge consecutive `is_rect` draws (including the
    // two triangles of every rectangle) iff both are rects and their derived
    // presentation bounds match exactly.
    if *a_rect != *b_rect {
        return false;
    }
    if *a_rect && rect_presentation_uv_bounds(a) != rect_presentation_uv_bounds(b) {
        return false;
    }
    sa_compare == sb_compare
        && sa_depth_write == sb_depth_write
        && sa_scissor == sb_scissor
        && sa_words[0] == sb_words[0]
        && a_point == b_point
        && a_sprite == b_sprite
        && a_combine == b_combine
        && a_tile == b_tile
        && sa_tile_override == sb_tile_override
        && a_blend == b_blend
        && a_prim == b_prim
        && a_env == b_env
        && a_blend_color == b_blend_color
        && a_raster == b_raster
        && a_extent == b_extent
        && a_alpha_cmp == b_alpha_cmp
        && a_depth_cmp == b_depth_cmp
        && a_depth_upd == b_depth_upd
        && a_cov_dst == b_cov_dst
        && a_img_read == b_img_read
        && a_force_blend == b_force_blend
        && a_aa == b_aa
        && a_cov_alpha == b_cov_alpha
        && a_alpha_cov == b_alpha_cov
        && sa_words == sb_words
        && a_tmem == b_tmem
}

/// A replay ready to raster: `states` runs parallel to `fixtures`.
#[derive(Default)]
pub(crate) struct HostReplay {
    pub(crate) fixtures: Vec<TriangleFixture>,
    pub(crate) states: Vec<HostDrawState>,
}

impl HostReplay {
    /// `fs_host` disables TMEM validity and format rejections (except the
    /// explicit bilinear sampler format guard). Any draw whose reachable
    /// `LOD_TILES` mip range contains an unbound tile, any non-LOD `TEXEL0` or
    /// `TEXEL1` draw whose effective tile is unbound, or any bilinear-filtered
    /// draw on an unsupported format can write a non-OK status. When every
    /// reachable tile is statically verified OK, the status attachment is
    /// guaranteed all `TMEM_SAMPLE_STATUS_OK`, so we skip `StoreOp::Store`,
    /// the status-reduce compute pass, and the synchronous `SyncDiagnostic`
    /// GPU-CPU wait.
    pub(super) fn needs_status_check(&self) -> bool {
        self.fixtures.iter().zip(&self.states).any(|(fixture, state)| {
            let flags = state.words[0];
            let bilinear = (state.words[14] & 3) == HOST_TEX_FILTER_BILINEAR;
            if (flags & HOST_FLAG_LOD_TILES) != 0 {
                let base = state.words[1];
                let max_level = state.words[2];
                let detail = u32::from((flags & HOST_FLAG_DETAIL) != 0);
                let span = max_level.saturating_add(detail).min(7);
                for offset in 0..=span {
                    if !host_tile_guaranteed_ok(&state.words, base.wrapping_add(offset), bilinear) {
                        return true;
                    }
                }
                return false;
            }
            if (flags & HOST_FLAG_TEXEL0) != 0 {
                let tile = state.tile_binding_override.unwrap_or(fixture.tile_binding);
                if tile.bound == 0
                    || (bilinear
                        && !host_tile_format_supported_for_bilinear(
                            tile.format,
                            tile.pixel_size,
                            tile.lut_mode,
                        ))
                {
                    return true;
                }
            }
            if (flags & HOST_FLAG_TEXEL1) != 0
                && !host_tile_guaranteed_ok(&state.words, state.words[1].wrapping_add(1), bilinear)
            {
                return true;
            }
            false
        })
    }
}

/// Shader module selector for host-replay fragment specialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HostShaderModule {
    Solid,
    Fast,
    /// Status-checked `fs_host` or sprite-filtered color-only shader
    /// specialized to a single active [`crate::PresentationSpriteFilter`] so
    /// unused sprite filters are never compiled into the pipeline.
    Sprite(crate::PresentationSpriteFilter),
}

impl HostShaderModule {
    pub(super) const fn sprite_index(filter: crate::PresentationSpriteFilter) -> usize {
        match filter {
            crate::PresentationSpriteFilter::Off => 0,
            crate::PresentationSpriteFilter::Smooth => 1,
            crate::PresentationSpriteFilter::EdgeSmooth => 2,
            crate::PresentationSpriteFilter::Smart2d => 3,
        }
    }
}

/// Self-contained specification for compiling one missing host-replay pipeline
/// slot. Collected and deduplicated once per frame so non-Metal backends can
/// compile a frame's missing pipelines in parallel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HostPipelineBuildSpec {
    pub(super) slot_index: usize,
    pub(super) compare: HostDepthCompare,
    pub(super) depth_write: bool,
    pub(super) variant: HostColorVariant,
    pub(super) module_kind: HostShaderModule,
}

impl HostPipelineBuildSpec {
    /// Longest-processing-time-first ordering for parallel compilation so
    /// heavy sprite/discard pipelines start immediately instead of trailing
    /// at the tail on 4-core CI runners.
    const fn compile_weight(self) -> u8 {
        match self.module_kind {
            HostShaderModule::Sprite(crate::PresentationSpriteFilter::Smart2d) => 6,
            HostShaderModule::Sprite(crate::PresentationSpriteFilter::EdgeSmooth) => 5,
            HostShaderModule::Sprite(crate::PresentationSpriteFilter::Smooth) => 4,
            HostShaderModule::Sprite(crate::PresentationSpriteFilter::Off) => 3,
            HostShaderModule::Fast => match self.variant {
                HostColorVariant::DiscardFast => 2,
                _ => 1,
            },
            HostShaderModule::Solid => 0,
        }
    }
}

pub(super) fn effective_sprite_filter(
    fixture: &TriangleFixture,
    state: &HostDrawState,
) -> crate::PresentationSpriteFilter {
    let flags = state.words[0];
    let uses_sprite = (flags & HOST_FLAG_TEXEL0) != 0
        && fixture.point_sampling
        && fixture.sprite_filter != crate::PresentationSpriteFilter::Off
        && (fixture.is_rect || fixture.sprite_filter != crate::PresentationSpriteFilter::Smart2d);
    if uses_sprite {
        fixture.sprite_filter
    } else {
        crate::PresentationSpriteFilter::Off
    }
}

/// Pipeline specialization for color-only host replay (`store_status == false`).
///
/// Separating opaque no-`discard` draws (`blend: None`) from blended and
/// alpha-discarding draws re-enables Apple Silicon TBDR Hidden Surface Removal
/// and Early-Z, while splitting single-tile / fast 3D draws into stripped shader
/// modules cuts both compile time and fragment register pressure.
#[cfg(all(test, feature = "host-gpu-tests"))]
static LAST_HOST_COLOR_VARIANTS_BY_ADDR: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<u32, u32>>,
> = std::sync::OnceLock::new();

#[cfg(all(test, feature = "host-gpu-tests"))]
pub(crate) fn take_recorded_host_color_variants_mask(addr: u32) -> u32 {
    LAST_HOST_COLOR_VARIANTS_BY_ADDR
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&addr)
        .unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostColorVariant {
    SolidOpaque = 0,
    SolidDepthOnly = 1,
    SingleTileOpaqueFast = 2,
    SingleTileBlendFast = 3,
    OpaqueFast = 4,
    OpaqueSprite = 5,
    BlendFast = 6,
    DiscardFast = 7,
    Full = 8,
}

impl HostColorVariant {
    #[cfg(all(test, feature = "host-gpu-tests"))]
    const COUNT: usize = 9;
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) const ALL_MASK: u32 = (1u32 << Self::COUNT) - 1;

    pub(super) fn classify(fixture: &TriangleFixture, state: &HostDrawState) -> Self {
        let flags = state.words[0];
        let keep = (flags & HOST_FLAG_KEEP_COLOR) != 0;
        let solid = (flags & HOST_FLAG_SOLID) != 0;
        let needs_discard = (flags & (HOST_FLAG_ALPHA_COMPARE | HOST_FLAG_COVERAGE_TIMES_ALPHA)) != 0;
        if keep && !needs_discard {
            return Self::SolidDepthOnly;
        }
        if solid {
            return if keep {
                Self::SolidDepthOnly
            } else {
                Self::SolidOpaque
            };
        }
        let uses_sprite_filter = (flags & HOST_FLAG_TEXEL0) != 0
            && fixture.point_sampling
            && fixture.sprite_filter != crate::PresentationSpriteFilter::Off
            && (fixture.is_rect || fixture.sprite_filter != crate::PresentationSpriteFilter::Smart2d);
        if needs_discard {
            return if uses_sprite_filter {
                Self::Full
            } else {
                Self::DiscardFast
            };
        }
        let opaque_blend = !keep && host_draw_blend_is_opaque(fixture, flags);
        if uses_sprite_filter {
            return if opaque_blend {
                Self::OpaqueSprite
            } else {
                Self::Full
            };
        }
        let single_tile_authentic =
            (flags & (HOST_FLAG_LOD_TILES | HOST_FLAG_TEXEL1 | HOST_FLAG_LOD)) == 0
                && state.words[14] == 0;
        if opaque_blend {
            if single_tile_authentic {
                Self::SingleTileOpaqueFast
            } else {
                Self::OpaqueFast
            }
        } else if single_tile_authentic {
            Self::SingleTileBlendFast
        } else {
            Self::BlendFast
        }
    }

    pub(super) fn module(
        self,
        fixture: &TriangleFixture,
        state: &HostDrawState,
    ) -> HostShaderModule {
        match self {
            Self::SolidOpaque | Self::SolidDepthOnly => HostShaderModule::Solid,
            Self::SingleTileOpaqueFast
            | Self::SingleTileBlendFast
            | Self::OpaqueFast
            | Self::BlendFast
            | Self::DiscardFast => HostShaderModule::Fast,
            Self::OpaqueSprite | Self::Full => {
                HostShaderModule::Sprite(effective_sprite_filter(fixture, state))
            }
        }
    }

    const fn entry_point(self) -> &'static str {
        match self {
            Self::SolidOpaque | Self::SolidDepthOnly => "fs_host_color_only_solid",
            Self::SingleTileOpaqueFast | Self::SingleTileBlendFast => {
                "fs_host_color_only_single_tile_fast"
            }
            Self::OpaqueFast | Self::BlendFast => "fs_host_color_only_nodiscard_fast",
            Self::OpaqueSprite => "fs_host_color_only_nodiscard_sprite",
            Self::DiscardFast => "fs_host_color_only_discard_fast",
            Self::Full => "fs_host_color_only",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::SolidOpaque => "fn64-host-replay-solid",
            Self::SolidDepthOnly => "fn64-host-replay-depth-only",
            Self::SingleTileOpaqueFast => "fn64-host-replay-single-opaque",
            Self::SingleTileBlendFast => "fn64-host-replay-single-blend",
            Self::OpaqueFast => "fn64-host-replay-opaque-fast",
            Self::OpaqueSprite => "fn64-host-replay-opaque-sprite",
            Self::BlendFast => "fn64-host-replay-blend-fast",
            Self::DiscardFast => "fn64-host-replay-discard-fast",
            Self::Full => "fn64-host-replay-color-only",
        }
    }

    const fn color_target(self) -> Option<wgpu::ColorTargetState> {
        let blend = match self {
            Self::SolidOpaque
            | Self::SolidDepthOnly
            | Self::SingleTileOpaqueFast
            | Self::OpaqueFast
            | Self::OpaqueSprite => None,
            Self::SingleTileBlendFast | Self::BlendFast | Self::DiscardFast | Self::Full => {
                Some(wgpu::BlendState {
                    color: wgpu::BlendComponent {
                        src_factor: wgpu::BlendFactor::One,
                        dst_factor: wgpu::BlendFactor::SrcAlpha,
                        operation: wgpu::BlendOperation::Add,
                    },
                    alpha: wgpu::BlendComponent::REPLACE,
                })
            }
        };
        let write_mask = match self {
            Self::SolidDepthOnly => wgpu::ColorWrites::empty(),
            _ => wgpu::ColorWrites::COLOR,
        };
        Some(wgpu::ColorTargetState {
            format: COLOR_FORMAT,
            blend,
            write_mask,
        })
    }
}

fn host_draw_blend_is_opaque(fixture: &TriangleFixture, flags: u32) -> bool {
    if (flags & HOST_FLAG_COPY) != 0 {
        return true;
    }
    if (flags & HOST_FLAG_COVERAGE_TIMES_ALPHA) != 0 {
        return false;
    }
    let force = (flags & HOST_FLAG_FORCE_BLEND) != 0;
    let c0 = fixture.blend_params.cycle0;
    if (flags & HOST_FLAG_TWO_CYCLE) != 0 {
        let c1 = fixture.blend_params.cycle1;
        let mem0 =
            c0.p == BlendColorInput::Framebuffer || c0.m == BlendColorInput::Framebuffer;
        if force {
            c1.p != BlendColorInput::Framebuffer
                && c1.m != BlendColorInput::Framebuffer
                && (!mem0
                    || (c1.p != BlendColorInput::Combined && c1.m != BlendColorInput::Combined))
        } else {
            c1.p != BlendColorInput::Framebuffer && (!mem0 || c1.p != BlendColorInput::Combined)
        }
    } else if force {
        c0.p != BlendColorInput::Framebuffer && c0.m != BlendColorInput::Framebuffer
    } else {
        c0.p != BlendColorInput::Framebuffer
    }
}

pub(super) struct HostPipelines {
    sample_count: u32,
    status_format: Option<wgpu::TextureFormat>,
    /// Tracks which shader modules have already queued their Metal prewarm
    /// slots so each title only prewarms the shader family it uses.
    prewarmed_solid: bool,
    prewarmed_fast: bool,
    prewarmed_sprite: [bool; 4],
    /// Lazily compiled pipelines indexed by `depth_slot * Self::COLOR_SLOTS_PER_DEPTH + sub_slot`
    /// when `status_format.is_none()`, or `depth_slot * 4 + sprite_idx` when `status_format.is_some()`.
    /// Stored in per-slot `OnceLock`s so distinct missing slots can compile in
    /// parallel without mutexes or lock-order hazards.
    slots: Vec<std::sync::OnceLock<wgpu::RenderPipeline>>,
}

impl HostPipelines {
    /// 7 non-sprite color variants + 2 sprite variants (`OpaqueSprite`, `Full`)
    /// × 4 `PresentationSpriteFilter` specializations = 15 slots per depth state.
    const COLOR_SLOTS_PER_DEPTH: usize = 15;
    const STATUS_SLOTS_PER_DEPTH: usize = 4;
    const MAX_SLOTS: usize = 8 * Self::COLOR_SLOTS_PER_DEPTH;

    pub(super) fn new(sample_count: u32, status_format: Option<wgpu::TextureFormat>) -> Self {
        let count = if status_format.is_some() {
            8 * Self::STATUS_SLOTS_PER_DEPTH
        } else {
            8 * Self::COLOR_SLOTS_PER_DEPTH
        };
        Self {
            sample_count,
            status_format,
            prewarmed_solid: false,
            prewarmed_fast: false,
            prewarmed_sprite: [false; 4],
            slots: (0..count).map(|_| std::sync::OnceLock::new()).collect(),
        }
    }

    fn color_sub_slot(variant: HostColorVariant, filter: crate::PresentationSpriteFilter) -> usize {
        let sprite_idx = HostShaderModule::sprite_index(filter);
        match variant {
            HostColorVariant::SolidOpaque => 0,
            HostColorVariant::SolidDepthOnly => 1,
            HostColorVariant::SingleTileOpaqueFast => 2,
            HostColorVariant::SingleTileBlendFast => 3,
            HostColorVariant::OpaqueFast => 4,
            HostColorVariant::BlendFast => 5,
            HostColorVariant::DiscardFast => 6,
            HostColorVariant::OpaqueSprite => 7 + sprite_idx,
            HostColorVariant::Full => 11 + sprite_idx,
        }
    }

    fn slot_index(
        &self,
        fixture: &TriangleFixture,
        state: &HostDrawState,
    ) -> (usize, HostColorVariant) {
        let compare = HostDepthCompare::ALL
            .iter()
            .position(|held| *held == state.compare)
            .expect("every comparison has a pipeline");
        let depth_slot = compare * 2 + usize::from(state.depth_write);
        let filter = effective_sprite_filter(fixture, state);
        if self.status_format.is_some() {
            (
                depth_slot * Self::STATUS_SLOTS_PER_DEPTH + HostShaderModule::sprite_index(filter),
                HostColorVariant::Full,
            )
        } else {
            let variant = HostColorVariant::classify(fixture, state);
            (
                depth_slot * Self::COLOR_SLOTS_PER_DEPTH + Self::color_sub_slot(variant, filter),
                variant,
            )
        }
    }

    fn queue_spec_if_missing(
        &self,
        spec: HostPipelineBuildSpec,
        seen_slot: &mut [bool; Self::MAX_SLOTS],
        missing_specs: &mut Vec<HostPipelineBuildSpec>,
    ) {
        if self.slots[spec.slot_index].get().is_none() && !seen_slot[spec.slot_index] {
            seen_slot[spec.slot_index] = true;
            missing_specs.push(spec);
        }
    }

    fn collect_metal_prewarm_specs(
        &mut self,
        module_kind: HostShaderModule,
        seen_slot: &mut [bool; Self::MAX_SLOTS],
        missing_specs: &mut Vec<HostPipelineBuildSpec>,
    ) {
        if self.status_format.is_some() {
            // Status-checked `fs_host` is a rare fallback path (only hit when
            // a reachable tile is unbound or an unsupported bilinear format is
            // drawn). Prewarming all 8 depth slots per active `Sprite(filter)`
            // multiplies pipeline creation by 8x even on Metal (measured
            // 0.27s vs 1.85s on `host_replay_fast_variants`), so compile only
            // the status slots actually required by the frame.
            return;
        }
        // Prewarm only the shader family this title actually invokes so 3D
        // titles never compile sprite-edge pipelines and 2D sprite titles
        // never compile multi-tile/LOD 3D pipelines, while eliminating
        // mid-gameplay pipeline compile stalls after warmup on Metal.
        let (filter, targets): (
            crate::PresentationSpriteFilter,
            &[(HostDepthCompare, bool, HostColorVariant)],
        ) = match module_kind {
            HostShaderModule::Solid => {
                if self.prewarmed_solid {
                    return;
                }
                self.prewarmed_solid = true;
                (
                    crate::PresentationSpriteFilter::Off,
                    &[
                        (HostDepthCompare::Always, false, HostColorVariant::SolidOpaque),
                        (HostDepthCompare::Nearer, true, HostColorVariant::SolidOpaque),
                        (HostDepthCompare::Nearer, false, HostColorVariant::SolidOpaque),
                        (HostDepthCompare::Nearer, true, HostColorVariant::SolidDepthOnly),
                    ],
                )
            }
            HostShaderModule::Fast => {
                if self.prewarmed_fast {
                    return;
                }
                self.prewarmed_fast = true;
                (
                    crate::PresentationSpriteFilter::Off,
                    &[
                        (HostDepthCompare::Always, false, HostColorVariant::SingleTileOpaqueFast),
                        (HostDepthCompare::Always, false, HostColorVariant::SingleTileBlendFast),
                        (HostDepthCompare::Nearer, true, HostColorVariant::SingleTileOpaqueFast),
                        (HostDepthCompare::Nearer, true, HostColorVariant::SingleTileBlendFast),
                        (HostDepthCompare::Nearer, false, HostColorVariant::SingleTileOpaqueFast),
                        (HostDepthCompare::Nearer, false, HostColorVariant::SingleTileBlendFast),
                        (HostDepthCompare::Nearer, true, HostColorVariant::OpaqueFast),
                        (HostDepthCompare::Nearer, true, HostColorVariant::DiscardFast),
                        (HostDepthCompare::Nearer, false, HostColorVariant::BlendFast),
                        (HostDepthCompare::Always, false, HostColorVariant::DiscardFast),
                    ],
                )
            }
            HostShaderModule::Sprite(filter) => {
                let sprite_idx = HostShaderModule::sprite_index(filter);
                if self.prewarmed_sprite[sprite_idx] {
                    return;
                }
                self.prewarmed_sprite[sprite_idx] = true;
                (
                    filter,
                    &[
                        (HostDepthCompare::Always, false, HostColorVariant::OpaqueSprite),
                        (HostDepthCompare::Always, false, HostColorVariant::Full),
                        (HostDepthCompare::Nearer, true, HostColorVariant::Full),
                        (HostDepthCompare::Nearer, false, HostColorVariant::Full),
                        (HostDepthCompare::Decal, false, HostColorVariant::Full),
                        (HostDepthCompare::Nearer, true, HostColorVariant::OpaqueSprite),
                    ],
                )
            }
        };
        for &(compare, depth_write, variant) in targets {
            let depth_slot = HostDepthCompare::ALL
                .iter()
                .position(|held| *held == compare)
                .expect("every comparison has a slot")
                * 2
                + usize::from(depth_write);
            let slot_index = depth_slot * Self::COLOR_SLOTS_PER_DEPTH
                + Self::color_sub_slot(variant, filter);
            self.queue_spec_if_missing(
                HostPipelineBuildSpec {
                    slot_index,
                    compare,
                    depth_write,
                    variant,
                    module_kind,
                },
                seen_slot,
                missing_specs,
            );
        }
    }

    /// Resolve every batch's pipeline slot and return the deduplicated list of
    /// missing slots to compile for this frame (ordered heaviest-first for
    /// parallel work-stealing on non-Metal backends).
    pub(super) fn plan_batch_slots(
        &mut self,
        backend: wgpu::Backend,
        fixtures: &[TriangleFixture],
        states: &[HostDrawState],
        batches: &[(usize, u32, u32)],
    ) -> (Vec<usize>, Vec<HostPipelineBuildSpec>) {
        let mut batch_pipelines = Vec::with_capacity(batches.len());
        let mut seen_slot = [false; Self::MAX_SLOTS];
        let mut missing_specs = Vec::new();
        let with_status = self.status_format.is_some();
        for &(rep_idx, _, _) in batches {
            let fixture = &fixtures[rep_idx];
            let state = &states[rep_idx];
            let (slot_index, variant) = self.slot_index(fixture, state);
            batch_pipelines.push(slot_index);
            let module_kind = if with_status {
                HostShaderModule::Sprite(effective_sprite_filter(fixture, state))
            } else {
                variant.module(fixture, state)
            };
            // Batch prewarming is fast on Metal (shared compiled MTLLibrary)
            // and avoids mid-gameplay hitches there. On Vulkan, DX12, and
            // llvmpipe each PSO compiles independently, so build only the
            // exact slots used by this frame (in parallel).
            if backend == wgpu::Backend::Metal {
                self.collect_metal_prewarm_specs(module_kind, &mut seen_slot, &mut missing_specs);
            }
            if self.slots[slot_index].get().is_none() && !seen_slot[slot_index] {
                let depth_slot = if with_status {
                    slot_index / Self::STATUS_SLOTS_PER_DEPTH
                } else {
                    slot_index / Self::COLOR_SLOTS_PER_DEPTH
                };
                let compare = HostDepthCompare::ALL[depth_slot / 2];
                let depth_write = depth_slot % 2 == 1;
                self.queue_spec_if_missing(
                    HostPipelineBuildSpec {
                        slot_index,
                        compare,
                        depth_write,
                        variant,
                        module_kind,
                    },
                    &mut seen_slot,
                    &mut missing_specs,
                );
            }
        }
        if missing_specs.len() > 1 {
            missing_specs.sort_by_key(|spec| std::cmp::Reverse(spec.compile_weight()));
        }
        (batch_pipelines, missing_specs)
    }

    pub(super) fn ensure_compiled_slot(
        &self,
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        vertex: &wgpu::ShaderModule,
        fragment: &wgpu::ShaderModule,
        spec: HostPipelineBuildSpec,
    ) {
        let _ = self.slots[spec.slot_index].get_or_init(|| {
            let (entry_point, label, targets_with, targets_only) = match self.status_format {
                Some(format) => {
                    let color_target = HostColorVariant::Full.color_target();
                    let status_target = Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState {
                            color: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::One,
                                operation: wgpu::BlendOperation::Max,
                            },
                            alpha: wgpu::BlendComponent::REPLACE,
                        }),
                        write_mask: wgpu::ColorWrites::RED,
                    });
                    (
                        "fs_host",
                        "fn64-host-replay",
                        [color_target, status_target],
                        None,
                    )
                }
                None => (
                    spec.variant.entry_point(),
                    spec.variant.label(),
                    [None, None],
                    Some([spec.variant.color_target()]),
                ),
            };
            let targets: &[Option<wgpu::ColorTargetState>] = match &targets_only {
                Some(only) => only.as_slice(),
                None => targets_with.as_slice(),
            };
            device.recorded_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: vertex,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[Some(RasterVertex::layout())],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH_FORMAT,
                    depth_write_enabled: Some(spec.depth_write),
                    depth_compare: Some(spec.compare.function()),
                    stencil: wgpu::StencilState::default(),
                    bias: spec.compare.bias(),
                }),
                multisample: wgpu::MultisampleState {
                    count: self.sample_count,
                    ..wgpu::MultisampleState::default()
                },
                fragment: Some(wgpu::FragmentState {
                    module: fragment,
                    entry_point: Some(entry_point),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets,
                }),
                multiview_mask: None,
                cache: None,
            })
        });
    }

    fn get(&self, index: usize) -> &wgpu::RenderPipeline {
        self.slots[index]
            .get()
            .expect("host replay pipeline slot ensured before render pass")
    }
}

impl TrianglePipelineRenderer {
    /// Encode every draw, in order, in one render pass using the state-batched
    /// runs prepared by `FixtureUpload::upload_host_batched`.
    ///
    /// When `clear_color` is `Some(color)`, the pass clears its color
    /// attachment directly instead of opening a separate seed-clear pass.
    /// Continuations need both the unresolved samples and their depth.
    pub(super) fn encode_host_replay(
        &mut self,
        encoder: &mut TimedEncoder,
        fixtures: &[TriangleFixture],
        states: &[HostDrawState],
        layout: &FixtureLayout,
        targets: FixtureRunTargets<'_>,
        clear_color: Option<wgpu::Color>,
        store_status: bool,
    ) {
        let batch_count = self.fixture_upload.host_batches().len();
        let groups: Vec<_> = (0..batch_count)
            .map(|batch_idx| {
                self.fixture_upload.host_bind_group(
                    batch_idx,
                    layout,
                    &self.gpu.device,
                    &self.bind_group_layout,
                )
            })
            .collect();
        let hd_groups = targets
            .hd_bind_groups
            .expect("a host replay binds HD textures");
        let multisampled = targets.resolve_view.is_some();
        let batch_pipelines: Vec<usize> = {
            #[cfg(all(test, feature = "host-gpu-tests"))]
            if !store_status {
                let recorded_addr = self
                    .geometry_span_key()
                    .map_or(0, |key| key.address().get());
                let mut mask = 0u32;
                for &(rep_idx, _, _) in self.fixture_upload.host_batches() {
                    let v = HostColorVariant::classify(&fixtures[rep_idx], &states[rep_idx]);
                    mask |= 1u32 << (v as u32);
                }
                *LAST_HOST_COLOR_VARIANTS_BY_ADDR
                    .get_or_init(Default::default)
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .entry(recorded_addr)
                    .or_insert(0) |= mask;
            }
            let presentation_pipelines = self
                .presentation_pipelines
                .as_mut()
                .expect("presentation resources build their pipelines");
            presentation_pipelines.ensure_host_slots_for_batches(
                &self.gpu.device,
                self.gpu.backend,
                multisampled,
                store_status,
                fixtures,
                states,
                self.fixture_upload.host_batches(),
            )
        };
        let pipelines = self
            .presentation_pipelines
            .as_ref()
            .expect("presentation resources build their pipelines")
            .host(multisampled, store_status);
        let color_load = clear_color.map_or(wgpu::LoadOp::Load, wgpu::LoadOp::Clear);
        let color_attachment = Some(wgpu::RenderPassColorAttachment {
            view: targets.color_view,
            resolve_target: targets.resolve_view,
            depth_slice: None,
            ops: wgpu::Operations {
                load: color_load,
                store: wgpu::StoreOp::Store,
            },
        });
        let color_only_attachments = [color_attachment.clone()];
        let status_attachments = [
            color_attachment,
            Some(wgpu::RenderPassColorAttachment {
                view: targets.status_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            }),
        ];
        let color_attachments: &[Option<wgpu::RenderPassColorAttachment<'_>>] = if store_status {
            &status_attachments
        } else {
            &color_only_attachments
        };
        let samples = encoder.timer.pass(GpuPass::HostReplay);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fn64-host-replay"),
            color_attachments,
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: targets.depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: if targets.clear_depth {
                        wgpu::LoadOp::Clear(1.0)
                    } else {
                        wgpu::LoadOp::Load
                    },
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: samples.render(),
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if let HdBindGroups::Shared(shared) = hd_groups {
            pass.set_bind_group(1, shared, &[]);
        }
        if let Some(vb) = self.fixture_upload.host_vertex_buffer() {
            pass.set_vertex_buffer(0, vb.slice(..));
        }
        let mut bound_pipeline = None;
        let mut bound_scissor = None;
        for (batch_idx, &(rep_idx, first_vertex, vertex_count)) in
            self.fixture_upload.host_batches().iter().enumerate()
        {
            let state = &states[rep_idx];
            let pipeline = batch_pipelines[batch_idx];
            if bound_pipeline != Some(pipeline) {
                pass.set_pipeline(pipelines.get(pipeline));
                bound_pipeline = Some(pipeline);
            }
            if bound_scissor != Some(state.scissor) {
                let [x, y, width, height] = state.scissor;
                pass.set_scissor_rect(x, y, width, height);
                bound_scissor = Some(state.scissor);
            }
            pass.set_bind_group(0, &groups[batch_idx], &[]);
            if let HdBindGroups::PerDraw(per_draw) = hd_groups {
                pass.set_bind_group(1, &per_draw[batch_idx], &[]);
            }
            pass.draw(first_vertex..first_vertex + vertex_count, 0..1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::targets::{
        ResolvedFragmentBlendParams, TriangleRasterParams, TriangleTargetExtent,
        EMPTY_EXTRA_TRIANGLES,
    };
    use crate::tmem::{TileBindingParams, TmemGpuProjection};

    fn sample_fixture() -> TriangleFixture {
        TriangleFixture {
            vertices: [RasterVertex {
                position: [0.0, 0.0, 0.5, 1.0],
                uv: [0.0, 0.0],
                color: [1.0, 1.0, 1.0, 1.0],
            }; 3],
            raster_params: TriangleRasterParams {
                resolution: [64.0, 64.0],
                screen_scale: [1.0, 1.0],
                screen_offset: [0.0, 0.0],
            },
            combine_params: crate::CombineParams::from_wire(0, 0),
            extent: TriangleTargetExtent {
                width: 64,
                height: 64,
            },
            tmem: TmemGpuProjection {
                bytes: [0; fn64_render_ir::TMEM_BYTES as usize],
                validity_words: [0; crate::TMEM_VALIDITY_WORDS],
            },
            tile_binding: TileBindingParams {
                bound: 1,
                format: 0,
                pixel_size: 2,
                lut_mode: 0,
                ..TileBindingParams::unbound()
            },
            point_sampling: false,
            alpha_compare_mode: crate::state::AlphaCompare::None,
            blend_color: crate::state::Color4::from_wire(0x0000_00ff),
            env_color: crate::state::Color4::from_wire(0xffff_ffff),
            prim_color: crate::state::PrimColor::from_wire(0, 0xffff_ffff),
            blend_params: ResolvedFragmentBlendParams::NO_OP,
            depth_compare_enabled: true,
            depth_update_enabled: true,
            coverage_destination: crate::state::CoverageDestination::Clamp,
            image_read_enabled: false,
            force_blend: false,
            antialias_enabled: false,
            coverage_times_alpha: false,
            alpha_coverage_select: false,
            is_rect: false,
            sprite_filter: crate::PresentationSpriteFilter::Off,
        }
    }

    fn sample_state() -> HostDrawState {
        HostDrawState {
            scissor: [0, 0, 64, 64],
            compare: HostDepthCompare::Nearer,
            depth_write: true,
            extra_triangle_count: 0,
            extra_triangles: EMPTY_EXTRA_TRIANGLES,
            tile_binding_override: None,
            words: [0; HOST_WORDS],
        }
    }

    fn set_tile_word(
        words: &mut [u32; HOST_WORDS],
        tile: u32,
        bound: u32,
        format: u32,
        pixel_size: u32,
        lut_mode: u32,
    ) {
        let at = HOST_TILE_TABLE + ((tile & 7) as usize) * HOST_TILE_WORDS;
        words[at + TILE_WORD_BOUND] = bound;
        words[at + TILE_WORD_FORMAT] = format;
        words[at + TILE_WORD_PIXEL_SIZE] = pixel_size;
        words[at + TILE_WORD_LUT_MODE] = lut_mode;
    }

    #[test]
    fn needs_status_check_skips_sync_when_all_reachable_lod_tiles_are_bound() {
        let fixture = sample_fixture();
        let mut state = sample_state();
        // LOD_TILES with base=6, max_level=2 -> reachable tiles are 6, 7, 0 (mod 8).
        state.words[0] = HOST_FLAG_LOD_TILES | HOST_FLAG_TEXEL0 | HOST_FLAG_TEXEL1;
        state.words[1] = 6;
        state.words[2] = 2;
        set_tile_word(&mut state.words, 6, 1, 0, 2, 0);
        set_tile_word(&mut state.words, 7, 1, 0, 2, 0);
        set_tile_word(&mut state.words, 0, 1, 0, 2, 0);
        // Tile 1..=5 remain unbound, outside base..=base+max_level.
        let replay = HostReplay {
            fixtures: vec![fixture],
            states: vec![state],
        };
        assert!(
            !replay.needs_status_check(),
            "bound reachable mip range must skip sync status check"
        );

        // Turning on DETAIL extends reachable range to tile 1, which is unbound.
        let mut with_detail = state;
        with_detail.words[0] |= HOST_FLAG_DETAIL;
        let detail_replay = HostReplay {
            fixtures: vec![fixture],
            states: vec![with_detail],
        };
        assert!(
            detail_replay.needs_status_check(),
            "unbound detail mip tile must trigger sync status check"
        );

        // Unbinding tile 0 inside base..=base+max_level must trigger sync status check.
        let mut missing_mip = state;
        set_tile_word(&mut missing_mip.words, 0, 0, 0, 2, 0);
        let missing_replay = HostReplay {
            fixtures: vec![fixture],
            states: vec![missing_mip],
        };
        assert!(
            missing_replay.needs_status_check(),
            "unbound mip tile inside base..=base+max_level must trigger sync status check"
        );

        // Bilinear filter on unsupported 32-bit IA tile must trigger sync status check.
        let mut bilinear_bad = sample_state();
        bilinear_bad.words[0] = HOST_FLAG_TEXEL0;
        bilinear_bad.words[14] = HOST_TEX_FILTER_BILINEAR;
        let mut bad_fixture = fixture;
        bad_fixture.tile_binding.format = 3; // IA
        bad_fixture.tile_binding.pixel_size = 3; // 32-bit
        let bad_replay = HostReplay {
            fixtures: vec![bad_fixture],
            states: vec![bilinear_bad],
        };
        assert!(bad_replay.needs_status_check());
    }

    #[test]
    fn needs_status_check_catches_unbound_non_lod_texel0_and_texel1_in_mixed_replay() {
        let bound_fixture = sample_fixture();
        let mut bound_lod_state = sample_state();
        bound_lod_state.words[0] = HOST_FLAG_LOD_TILES | HOST_FLAG_TEXEL0;
        bound_lod_state.words[1] = 0;
        bound_lod_state.words[2] = 1;
        set_tile_word(&mut bound_lod_state.words, 0, 1, 0, 2, 0);
        set_tile_word(&mut bound_lod_state.words, 1, 1, 0, 2, 0);

        // Non-LOD TEXEL0 draw with Authentic/Nearest filter (words[14] = 0/1)
        // whose effective fixture tile is unbound even when the tile table has
        // tile 0 populated (e.g. widescreen wing draw with texturing disabled).
        let mut unbound_fixture = sample_fixture();
        unbound_fixture.tile_binding = TileBindingParams::unbound();
        let mut non_lod_tex0 = sample_state();
        non_lod_tex0.words[0] = HOST_FLAG_TEXEL0;
        set_tile_word(&mut non_lod_tex0.words, 0, 1, 0, 2, 0);

        for filter_code in [0u32, 1u32] {
            let mut state = non_lod_tex0;
            state.words[14] = filter_code;
            let mixed = HostReplay {
                fixtures: vec![bound_fixture, unbound_fixture],
                states: vec![bound_lod_state, state],
            };
            assert!(
                mixed.needs_status_check(),
                "unbound non-LOD TEXEL0 with filter={filter_code} must trigger sync status check"
            );
        }

        // Non-LOD TEXEL1 draw with unbound tile (base + 1) must also trigger sync check.
        let mut non_lod_tex1 = sample_state();
        non_lod_tex1.words[0] = HOST_FLAG_TEXEL0 | HOST_FLAG_TEXEL1;
        non_lod_tex1.words[1] = 2;
        set_tile_word(&mut non_lod_tex1.words, 2, 1, 0, 2, 0);
        set_tile_word(&mut non_lod_tex1.words, 3, 0, 0, 2, 0);
        let mixed_tex1 = HostReplay {
            fixtures: vec![bound_fixture, bound_fixture],
            states: vec![bound_lod_state, non_lod_tex1],
        };
        assert!(
            mixed_tex1.needs_status_check(),
            "unbound non-LOD TEXEL1 must trigger sync status check"
        );

        // Once both TEXEL0 and TEXEL1 are bound, mixed replay skips sync check.
        set_tile_word(&mut non_lod_tex1.words, 3, 1, 0, 2, 0);
        let all_bound = HostReplay {
            fixtures: vec![bound_fixture, bound_fixture],
            states: vec![bound_lod_state, non_lod_tex1],
        };
        assert!(!all_bound.needs_status_check());
    }

    #[test]
    fn can_batch_host_draws_merges_identical_3d_draws_and_separates_rects_and_state_changes() {
        let a = sample_fixture();
        let sa = sample_state();
        let mut b = sample_fixture();
        b.vertices[0].position = [10.0, 20.0, 0.25, 1.0];
        let sb = sample_state();
        assert!(
            can_batch_host_draws(&a, &sa, &b, &sb),
            "consecutive non-rect draws differing only in vertices must batch"
        );

        let mut rect = b;
        rect.is_rect = true;
        assert!(
            !can_batch_host_draws(&a, &sa, &rect, &sb),
            "is_rect draws must never merge across each other"
        );

        let mut diff_scissor = sb;
        diff_scissor.scissor = [0, 0, 32, 32];
        assert!(!can_batch_host_draws(&a, &sa, &b, &diff_scissor));

        let mut diff_compare = sb;
        diff_compare.compare = HostDepthCompare::Decal;
        assert!(!can_batch_host_draws(&a, &sa, &b, &diff_compare));

        let mut diff_tmem = b;
        diff_tmem.tmem.bytes[0] = 0x5a;
        assert!(!can_batch_host_draws(&a, &sa, &diff_tmem, &sb));

        let mut diff_words = sb;
        diff_words.words[0] = HOST_FLAG_TEXEL0;
        assert!(!can_batch_host_draws(&a, &sa, &b, &diff_words));
    }

    #[test]
    fn can_batch_host_draws_merges_matching_texrect_triangles_and_separates_distinct_bounds() {
        let mut r0 = sample_fixture();
        r0.is_rect = true;
        r0.raster_params = TriangleRasterParams {
            resolution: [32.0, 32.0],
            screen_scale: [0.5, 0.5],
            screen_offset: [0.0, 0.0],
        };
        r0.extent = TriangleTargetExtent {
            width: 128,
            height: 128,
        };
        let v = |x, y, u, v| RasterVertex {
            position: [x, y, 0.0, 1.0],
            uv: [u, v],
            color: [1.0; 4],
        };
        r0.vertices = [v(-1.0, 1.0, 0.0, 0.0), v(-1.0, -1.0, 0.0, 512.0), v(1.0, 1.0, 512.0, 0.0)];
        let mut r1 = r0;
        r1.vertices = [v(1.0, 1.0, 512.0, 0.0), v(-1.0, -1.0, 0.0, 512.0), v(1.0, -1.0, 512.0, 512.0)];
        let s = sample_state();
        assert!(
            can_batch_host_draws(&r0, &s, &r1, &s),
            "both triangles of the same TextureRectangle share exact UV bounds and must batch"
        );

        let mut r_shifted = r1;
        r_shifted.vertices = [
            v(1.0, 1.0, 1024.0, 0.0),
            v(-1.0, -1.0, 512.0, 512.0),
            v(1.0, -1.0, 1024.0, 512.0),
        ];
        assert!(
            !can_batch_host_draws(&r0, &s, &r_shifted, &s),
            "TextureRectangles with different UV bounds must not merge"
        );
    }

    #[test]
    fn host_color_variant_classifies_solid_single_tile_opaque_blend_discard_and_sprite() {
        let mut f = sample_fixture();
        let mut s = sample_state();

        s.words[0] = HOST_FLAG_SOLID;
        assert_eq!(HostColorVariant::classify(&f, &s), HostColorVariant::SolidOpaque);

        s.words[0] = HOST_FLAG_SOLID | HOST_FLAG_KEEP_COLOR;
        assert_eq!(HostColorVariant::classify(&f, &s), HostColorVariant::SolidDepthOnly);

        s.words[0] = HOST_FLAG_TEXEL0;
        assert_eq!(
            HostColorVariant::classify(&f, &s),
            HostColorVariant::SingleTileOpaqueFast
        );

        // Two-cycle fog + opaque surface (neither cycle reads Framebuffer) stays opaque.
        s.words[0] = HOST_FLAG_TEXEL0 | HOST_FLAG_TWO_CYCLE;
        f.blend_params.cycle0.p = BlendColorInput::Fog;
        f.blend_params.cycle0.m = BlendColorInput::Combined;
        f.blend_params.cycle1.p = BlendColorInput::Combined;
        assert_eq!(
            HostColorVariant::classify(&f, &s),
            HostColorVariant::SingleTileOpaqueFast
        );

        // Force-blending with Framebuffer switches to blended variant.
        s.words[0] = HOST_FLAG_TEXEL0 | HOST_FLAG_FORCE_BLEND;
        f.blend_params.cycle0.p = BlendColorInput::Combined;
        f.blend_params.cycle0.m = BlendColorInput::Framebuffer;
        assert_eq!(
            HostColorVariant::classify(&f, &s),
            HostColorVariant::SingleTileBlendFast
        );

        // Multi-tile TEXEL1 / LOD routes to OpaqueFast (not SingleTile).
        s.words[0] = HOST_FLAG_TEXEL0 | HOST_FLAG_TEXEL1 | HOST_FLAG_TWO_CYCLE;
        f.blend_params.cycle0.m = BlendColorInput::Combined;
        assert_eq!(HostColorVariant::classify(&f, &s), HostColorVariant::OpaqueFast);

        // Alpha-compare / CVG_X_ALPHA without sprite filter routes to DiscardFast.
        s.words[0] = HOST_FLAG_TEXEL0 | HOST_FLAG_COVERAGE_TIMES_ALPHA;
        assert_eq!(HostColorVariant::classify(&f, &s), HostColorVariant::DiscardFast);

        // Point-sampled EdgeSmooth COPY rect routes to OpaqueSprite (no discard),
        // and with ALPHA_COMPARE routes to Full.
        f.point_sampling = true;
        f.is_rect = true;
        f.sprite_filter = crate::PresentationSpriteFilter::EdgeSmooth;
        s.words[0] = HOST_FLAG_TEXEL0 | HOST_FLAG_COPY;
        assert_eq!(HostColorVariant::classify(&f, &s), HostColorVariant::OpaqueSprite);
        s.words[0] |= HOST_FLAG_ALPHA_COMPARE;
        assert_eq!(HostColorVariant::classify(&f, &s), HostColorVariant::Full);
    }

    #[test]
    fn plan_batch_slots_deduplicates_orders_heaviest_first_and_gates_metal_prewarm() {
        let f_solid = sample_fixture();
        let mut s_solid = sample_state();
        s_solid.words[0] = HOST_FLAG_SOLID;

        let f_fast = sample_fixture();
        let mut s_discard = sample_state();
        s_discard.words[0] = HOST_FLAG_TEXEL0 | HOST_FLAG_COVERAGE_TIMES_ALPHA;

        let mut f_edge = sample_fixture();
        f_edge.point_sampling = true;
        f_edge.is_rect = true;
        f_edge.sprite_filter = crate::PresentationSpriteFilter::EdgeSmooth;
        let mut s_edge = sample_state();
        s_edge.words[0] = HOST_FLAG_TEXEL0 | HOST_FLAG_COPY;

        // Repeat solid and edge batches to prove deduplication preserves batch order.
        let fixtures = [f_solid, f_fast, f_edge, f_solid, f_edge];
        let states = [s_solid, s_discard, s_edge, s_solid, s_edge];
        let batches = [(0, 0, 3), (1, 3, 3), (2, 6, 3), (3, 9, 3), (4, 12, 3)];

        let mut vk_pipelines = HostPipelines::new(1, None);
        let (slot_ids, missing) =
            vk_pipelines.plan_batch_slots(wgpu::Backend::Vulkan, &fixtures, &states, &batches);
        assert_eq!(slot_ids.len(), 5);
        assert_eq!(slot_ids[0], slot_ids[3]);
        assert_eq!(slot_ids[2], slot_ids[4]);
        // Only the 3 unique slots used by this frame are queued on Vulkan,
        // ordered heaviest-first (EdgeSmooth -> DiscardFast -> SolidOpaque).
        assert_eq!(missing.len(), 3);
        assert_eq!(missing[0].variant, HostColorVariant::OpaqueSprite);
        assert_eq!(missing[1].variant, HostColorVariant::DiscardFast);
        assert_eq!(missing[2].variant, HostColorVariant::SolidOpaque);

        // Metal queues prewarm families without duplicating batch slots.
        let mut mtl_pipelines = HostPipelines::new(1, None);
        let (mtl_ids, mtl_missing) =
            mtl_pipelines.plan_batch_slots(wgpu::Backend::Metal, &fixtures, &states, &batches);
        assert_eq!(mtl_ids, slot_ids);
        let unique: std::collections::HashSet<usize> =
            mtl_missing.iter().map(|spec| spec.slot_index).collect();
        assert_eq!(unique.len(), mtl_missing.len(), "Metal prewarm slots must be unique");
        assert!(
            mtl_missing.len() > missing.len(),
            "Metal must retain per-module prewarming"
        );

        // Status-checked fallback compiles only the exact depth/sprite slots
        // used by the frame on both Vulkan and Metal (never speculative 8x).
        let mut vk_status = HostPipelines::new(1, Some(wgpu::TextureFormat::R8Unorm));
        let (_, vk_status_missing) = vk_status.plan_batch_slots(
            wgpu::Backend::Vulkan,
            &fixtures[2..3],
            &states[2..3],
            &[(0, 0, 3)],
        );
        assert_eq!(vk_status_missing.len(), 1);

        let mut mtl_status = HostPipelines::new(1, Some(wgpu::TextureFormat::R8Unorm));
        let (_, mtl_status_missing) = mtl_status.plan_batch_slots(
            wgpu::Backend::Metal,
            &fixtures[2..3],
            &states[2..3],
            &[(0, 0, 3)],
        );
        assert_eq!(mtl_status_missing.len(), 1);
    }
}

use fn64_render::NeutralTriangleVertex;

use super::presentation::RectPresentationBounds;
use super::TrianglePipelineError;
use crate::state::{AlphaCompare, Color4, CoverageDestination, OtherMode, PrimColor};
use crate::tmem::{TileBindingParams, TmemGpuProjection, TMEM_BYTE_WORDS, TMEM_VALIDITY_WORDS};
use crate::{neutral_vertex_to_raster_vertex, CombineParams};

pub(super) const RASTER_PARAMS_BYTES: u64 = 32;
pub(super) const COMBINE_PARAMS_BYTES: u64 = 48;
pub(super) const ALPHA_COMPARE_PARAMS_BYTES: u64 = 16;
pub(super) const COVERAGE_PARAMS_BYTES: u64 = 32;
pub(super) const MATERIAL_PARAMS_BYTES: u64 = 48;
pub(super) const TMEM_BYTES_BUFFER_SIZE: u64 = TMEM_BYTE_WORDS as u64 * 4;
pub(super) const TMEM_VALIDITY_BUFFER_SIZE: u64 = TMEM_VALIDITY_WORDS as u64 * 4;

/// RETIRED, and reserved so no future status reuses the code.
///
/// This was the enabled-TLUT low-half REFUSAL, mirroring the CPU reader's
/// `PhysicalTexelReadError::EnabledCiSourceOutsideLowHalf`. The low-half
/// rule itself is real and is still enforced -- RT64's
/// `src/shaders/TextureDecoder.hlsli:162-163` (pinned port source
/// `5473732a`) confines an enabled-TLUT index source to `RDP_TMEM_MASK16`
/// (`0x7FF`) exactly as it confines RGBA32. But RT64 confines it by
/// MASKING inside `implLoadTMEM` (`:17-25`), never by refusing, so both
/// lanes now wrap: `tmem/read.rs`'s `AddressScope::LowHalf` and
/// `tmem_sample.wgsl`'s `tmem_indexed_byte_address`. Wrapping preserves
/// what the refusal protected -- an index read can still never reach the
/// palette's own half -- without refusing a frame the RDP would draw.
///
/// One `RasterVS`-shaped vertex: RDP screen-pixel position, UV (unused by
/// this slice's textureless fragment shader, but present in the layout to
/// keep it stable for a future textured slice -- port card §3 step 1), and
/// interpolated color.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub struct RasterVertex {
    pub position: [f32; 4],
    pub uv: [f32; 2],
    pub color: [f32; 4],
}

impl RasterVertex {
    const ATTRIBUTES: [wgpu::VertexAttribute; 3] = wgpu::vertex_attr_array![
        0 => Float32x4,
        1 => Float32x2,
        2 => Float32x4,
    ];

    pub(super) const fn layout() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: core::mem::size_of::<RasterVertex>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &Self::ATTRIBUTES,
        }
    }

    pub(super) fn to_bytes(self) -> [u8; 40] {
        let mut bytes = [0u8; 40];
        bytes[0..16].copy_from_slice(bytemuck_f32x4(self.position).as_slice());
        bytes[16..24].copy_from_slice(bytemuck_f32x2(self.uv).as_slice());
        bytes[24..40].copy_from_slice(bytemuck_f32x4(self.color).as_slice());
        bytes
    }
}

pub(super) fn bytemuck_f32x4(values: [f32; 4]) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    for (chunk, value) in bytes.chunks_exact_mut(4).zip(values) {
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn bytemuck_f32x2(values: [f32; 2]) -> [u8; 8] {
    let mut bytes = [0u8; 8];
    for (chunk, value) in bytes.chunks_exact_mut(4).zip(values) {
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// Serializes the fragment shader's `FragmentCombineParams` uniform
/// (`shaders/triangle_pipeline_fragment.wgsl`): `low`/`high` at bytes 0..8
/// (the raw `SetCombine` wire split, `CombineParams::low`/`high`),
/// `texture_referenced` at bytes 8..12 (SHADE-only-triangle repair --
/// `CombineParams::references_texels_in_first_cycle`'s own doc), bytes
/// 12..16 select point filtering (bit 0), rectangle sample origin (bit 1),
/// the presentation sprite filter (bits 2..4), and presentation rectangle UV
/// clamping/centering (bit 4), bytes 16..32 hold `uv_bounds` (`vec4<f32>`),
/// and bytes 32..40 hold `rect_scale` (`vec2<f32>`, padded to 48 bytes).
pub(super) fn fragment_combine_params_bytes(
    combine_params: CombineParams,
    point: bool,
    is_rect: bool,
    sprite_filter: crate::PresentationSpriteFilter,
    rect_bounds: Option<RectPresentationBounds>,
) -> [u8; COMBINE_PARAMS_BYTES as usize] {
    let mut bytes = [0u8; COMBINE_PARAMS_BYTES as usize];
    bytes[0..4].copy_from_slice(&combine_params.low().to_le_bytes());
    bytes[4..8].copy_from_slice(&combine_params.high().to_le_bytes());
    let texture_referenced: u32 = combine_params.references_texels_in_first_cycle().into();
    bytes[8..12].copy_from_slice(&texture_referenced.to_le_bytes());
    let sprite = if point { sprite_filter as u32 } else { 0 };
    let bounds_flag = u32::from(is_rect && rect_bounds.is_some());
    let flags = u32::from(point) | u32::from(is_rect) << 1 | sprite << 2 | bounds_flag << 4;
    bytes[12..16].copy_from_slice(&flags.to_le_bytes());
    if let Some(bounds) = rect_bounds.filter(|_| is_rect) {
        for (slot, value) in bounds.uv_bounds.iter().enumerate() {
            let offset = 16 + slot * 4;
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[32..36].copy_from_slice(&bounds.rect_scale[0].to_le_bytes());
        bytes[36..40].copy_from_slice(&bounds.rect_scale[1].to_le_bytes());
    }
    bytes
}

/// Serializes the fragment shader's `FragmentAlphaCompareParams` uniform
/// (`shaders/triangle_pipeline_fragment.wgsl`, alpha-compare production card
/// §3b): `mode` at bytes 0..4 (`OtherMode::alpha_compare()`'s wire encoding,
/// guaranteed 0=`None` or 1=`Threshold` by the retrieval-time rejection of
/// `Reserved`/`Dither` -- see `raw_dpc::triangle_draw_data`'s and this
/// crate's `PlanCollector`'s own retrieval-time panics), `threshold_alpha`
/// at bytes 4..8 (`blend_color.rgba8()[3]`, i.e. `G_SETBLENDCOLOR.a`,
/// zero-extended to `u32`; `0` when `blend_color` is `None`, which only
/// happens for `mode == 0` -- the WGSL callable's `None` branch never reads
/// `threshold_alpha`, so this zero is never observed as a real threshold),
/// bytes 8..16 left zero (`_reserved_0`/`_reserved_1`, matching this file's
/// existing pad-to-16-byte-multiple convention).
pub(super) fn fragment_alpha_compare_params_bytes(
    mode: AlphaCompare,
    blend_color: Color4,
) -> [u8; ALPHA_COMPARE_PARAMS_BYTES as usize] {
    let mode_wire: u32 = match mode {
        AlphaCompare::None => 0,
        AlphaCompare::Threshold => 1,
        AlphaCompare::Dither => unreachable!(
            "submit_admitted_triangle received an alpha-compare mode ({mode:?}) that must have \
             been rejected at retrieval time before reaching the pipeline"
        ),
    };
    let threshold_alpha = u32::from(blend_color.rgba8()[3]);
    let mut bytes = [0u8; ALPHA_COMPARE_PARAMS_BYTES as usize];
    bytes[0..4].copy_from_slice(&mode_wire.to_le_bytes());
    bytes[4..8].copy_from_slice(&threshold_alpha.to_le_bytes());
    bytes
}

/// Serializes the fragment shader's `FragmentCoverageParams` uniform
/// (`shaders/triangle_pipeline_fragment.wgsl`, production coverage node 1):
/// all six already-decoded `OtherMode` coverage fields, one `u32` each (bool
/// fields 0/1), matching this file's existing pad-to-16-byte-multiple
/// convention (here padded to 32 bytes: six real fields plus two reserved
/// words).
///
/// This slice is the `Full`/no-image-read subset only (production coverage
/// node 1 card §3, "retained mechanics"). `Save`
/// (`CoverageDestination::Save`) always retrieval-time-panics: this pipeline
/// has no framebuffer-read mechanism to supply a real `memory: Coverage`
/// value (node 2, a separate unresolved architectural decision), so `Save`'s
/// pass-through-memory semantics cannot be honored at all -- a silent
/// substitute would be exactly the "silent no-op that hides corruption"
/// AGENTS.md forbids. `Clamp`/`Wrap` retrieval-time-panic only when
/// `image_read_enabled` is set, mirroring `Save`'s reasoning exactly: both
/// modes' accumulation math (`coverage_result`, `coverage.rs:149-166`) reads
/// `memory` whenever `image_read_enabled` is true, and this pipeline cannot
/// supply that value honestly either. With `image_read_enabled` clear,
/// memory coverage reads as full (`crate::coverage::memory_coverage`), so
/// `Clamp`/`Wrap` store `Coverage::FULL` (this slice's only supplied
/// `pixel` value) and `blend_enabled` is `force_blend`, and they pass
/// through this function. `Save` with `image_read_enabled` clear would also
/// store full; this slice still refuses it, a lane gap the CPU terminals
/// and `fn64-render-reference` do not share.
/// Loud panic, not a fallback: mirrors the `AlphaCompareMode::Reserved`/
/// `Dither` precedent's "reject before rasterization" shape exactly, applied
/// here at the pipeline's own submission boundary since no upstream
/// retrieval-time collector exists for coverage yet (this card's scope is
/// this crate's pipeline/shader files only, not `raw_dpc`/`production.rs`).
///
/// ## The `memory`-independent `Clamp`/`Wrap` admission
///
/// `Clamp`/`Wrap` with `image_read_enabled` are admitted **only** when the
/// unknown `memory` value provably cannot reach any shader output. That is
/// not a substituted coverage value: `memory_count` stays the `0u` literal
/// `fs_main` already passes, and the admission is conditioned on the
/// accumulation's result being unobservable rather than on it being correct.
///
/// `coverage_fragment_fn`'s result reaches `FragmentOutput` by exactly two
/// routes, both read off `shaders/triangle_pipeline_fragment.wgsl`:
///
/// 1. `output.color.a = coverage.adjusted_alpha`, guarded by
///    `alpha_coverage_select != 0u` (`:283-285`). `adjusted_alpha` is the
///    only consumer of `destination`/`adjusted_coverage`, and both
///    `destination` and `adjusted_coverage` are `memory`-dependent under
///    `Clamp`/`Wrap` + image read. With `alpha_coverage_select` clear this
///    route is dead, so `destination` is computed and discarded.
/// 2. `coverage.blend_enabled`, passed to `blend_fragment_cycle_fn` /
///    `blend_fragment_memory_composite_fn` (`:326`, `:344`).
///    `blend_enabled == force_blend || (antialias_enabled && !wraps)`
///    (`coverage.rs:149`), and `wraps` is the `memory`-dependent term. With
///    `force_blend` set the disjunction short-circuits to `true` for every
///    `memory` in `0..=8`, so this route is `memory`-independent too.
///
/// `wraps` itself is otherwise unexported: the shader writes it to no output
/// and this pipeline has no `clear_on_coverage` discard (the CPU reference's
/// `set_blended` consumer, `raster/draw.rs:598`, has no counterpart here).
///
/// So the admitted predicate is `!alpha_coverage_select && force_blend`, and
/// under it the draw's every observable output is a function of the supplied
/// `pixel` alone. Anything outside it -- `alpha_coverage_select` set, or
/// `force_blend` clear (where `antialias_enabled && !wraps` makes
/// `blend_enabled` genuinely read `memory`) -- still panics, and `Save`
/// still panics unconditionally since `destination = memory` has no
/// `memory`-independent case at all.
///
/// **This is a narrowing of the refusal, not an implementation of the read.**
/// No framebuffer coverage is read, and none is invented. A draw whose
/// coverage arithmetic would actually matter is refused exactly as before.
/// Measured, not assumed: all 60 of WM2000's frame-0 texrects latch low word
/// `0x005041c8` -- `cvg_dst=Wrap`, `IM_RD`, `AA_EN`, `CLR_ON_CVG`,
/// `FORCE_BL`, with `CVG_X_ALPHA` and `ALPHA_CVG_SEL` both clear -- which
/// satisfies this predicate (`docs/rt64/RT64-WM2000-REPLAY.md` §2's capture,
/// decoded per `state.rs`'s own bit accessors).
pub(super) fn fragment_coverage_params_bytes(
    coverage_destination: CoverageDestination,
    image_read_enabled: bool,
    force_blend: bool,
    antialias_enabled: bool,
    coverage_times_alpha: bool,
    alpha_coverage_select: bool,
) -> [u8; COVERAGE_PARAMS_BYTES as usize] {
    let coverage_destination_wire: u32 = match coverage_destination {
        CoverageDestination::Clamp | CoverageDestination::Wrap
            if image_read_enabled && (alpha_coverage_select || !force_blend) =>
        {
            panic!(
                "submit_admitted_triangle received coverage_destination={coverage_destination:?} \
                 with image_read_enabled=true and alpha_coverage_select={alpha_coverage_select} \
                 force_blend={force_blend}: this pipeline has no framebuffer-read mechanism to \
                 supply a real memory coverage value (node 2, out of scope), and this mode \
                 combination lets that value reach a shader output -- must be rejected before \
                 GPU submission, not silently substituted"
            )
        }
        CoverageDestination::Save => panic!(
            "submit_admitted_triangle received coverage_destination=Save: this pipeline has no \
             framebuffer-read mechanism to supply a real memory coverage value (node 2, out of \
             scope) -- must be rejected before GPU submission, not silently substituted"
        ),
        CoverageDestination::Clamp => 0,
        CoverageDestination::Wrap => 1,
        CoverageDestination::Full => 2,
    };
    let mut bytes = [0u8; COVERAGE_PARAMS_BYTES as usize];
    bytes[0..4].copy_from_slice(&coverage_destination_wire.to_le_bytes());
    bytes[4..8].copy_from_slice(&u32::from(image_read_enabled).to_le_bytes());
    bytes[8..12].copy_from_slice(&u32::from(force_blend).to_le_bytes());
    bytes[12..16].copy_from_slice(&u32::from(antialias_enabled).to_le_bytes());
    bytes[16..20].copy_from_slice(&u32::from(coverage_times_alpha).to_le_bytes());
    bytes[20..24].copy_from_slice(&u32::from(alpha_coverage_select).to_le_bytes());
    bytes
}

/// Serializes the fragment shader's `FragmentMaterialParams` uniform
/// (`shaders/triangle_pipeline_fragment.wgsl`, production literal combiner
/// Slice B): `env_color` at bytes 0..16 and `prim_color` at bytes 16..32
/// (both `Color4::normalized()`, RGBA8/255.0 -- RT64's own `setEnvColor`/
/// `setPrimColor` normalization, `RasterPS.hlsl:169-183`), `prim_lod_frac`
/// at bytes 32..36 (`PrimColor::lod().lod_frac_normalized()`, lodFrac/256.0,
/// matching `primLOD.x` in the same RT64 assembly), bytes 36..48 left zero
/// (`_reserved_0`/`_reserved_1`/`_reserved_2`). `None` (no `SetEnvColor`/
/// `SetPrimColor` before this triangle) serializes as all-zero, matching
/// `CombinerInputs`'s pre-Slice-B hardcoded default exactly.
pub(super) fn fragment_material_params_bytes(
    env_color: Color4,
    prim_color: PrimColor,
) -> [u8; MATERIAL_PARAMS_BYTES as usize] {
    let env = env_color.normalized();
    let (prim_rgba, prim_lod_frac) = (
        prim_color.color().normalized(),
        prim_color.lod().lod_frac_normalized(),
    );
    let mut bytes = [0u8; MATERIAL_PARAMS_BYTES as usize];
    bytes[0..16].copy_from_slice(&bytemuck_f32x4(env));
    bytes[16..32].copy_from_slice(&bytemuck_f32x4(prim_rgba));
    bytes[32..36].copy_from_slice(&prim_lod_frac.to_le_bytes());
    // bytes[36..48] left zero: _reserved_0/_reserved_1/_reserved_2.
    bytes
}

pub(super) const BLEND_PARAMS_BYTES: u64 = 80;

/// One resolved selector's wire number, matching
/// `shaders/blend_fragment_fn.wgsl`'s header encoding exactly
/// (`0=Combined/OneMinusA, 1=Framebuffer/FramebufferAlpha, 2=Blend/One,
/// 3=Fog/Zero` for color, and the alpha table `0=Combined, 1=Fog, 2=Shade,
/// 3=Zero`). Shared by `p`/`a`/`m`/`b` since `BlendColorInput`/
/// `BlendAlphaInput`/`BlendBInput::from_wire` all decode a raw 2-bit field
/// the same way; this helper just reads back the same wire value
/// `from_wire` was built from, via each enum's own discriminant order
/// (`Clone, Copy` closed enums, no hidden reserved encoding to worry about
/// per `crate::blend`'s own module doc).
const fn blend_color_input_wire(input: crate::blend::BlendColorInput) -> u32 {
    match input {
        crate::blend::BlendColorInput::Combined => 0,
        crate::blend::BlendColorInput::Framebuffer => 1,
        crate::blend::BlendColorInput::Blend => 2,
        crate::blend::BlendColorInput::Fog => 3,
    }
}

const fn blend_alpha_input_wire(input: crate::blend::BlendAlphaInput) -> u32 {
    match input {
        crate::blend::BlendAlphaInput::Combined => 0,
        crate::blend::BlendAlphaInput::Fog => 1,
        crate::blend::BlendAlphaInput::Shade => 2,
        crate::blend::BlendAlphaInput::Zero => 3,
    }
}

const fn blend_b_input_wire(input: crate::blend::BlendBInput) -> u32 {
    match input {
        crate::blend::BlendBInput::OneMinusA => 0,
        crate::blend::BlendBInput::FramebufferAlpha => 1,
        crate::blend::BlendBInput::One => 2,
        crate::blend::BlendBInput::Zero => 3,
    }
}

/// Typed host-side resolved fragment-blend parameter object (production
/// blend wiring slice 1, card §4): carries only the admitted subset's cycle
/// count/selectors/register bytes -- no raw parallel `OtherMode` decode, no
/// framebuffer-dependent field. Built once per admitted triangle by
/// `production.rs` from `crate::blend::BlendModeState`/`ResolvedBlendCycle`
/// (the same landed selector types `crate::blend`'s own CPU characterization
/// uses, reused here rather than re-decoded), after that caller has already
/// rejected any active cycle whose selectors need a framebuffer sample (see
/// `ResolvedBlendCycle::requires_framebuffer_sample`) -- constructing this
/// type at all is proof the admitted-subset gate already passed for this
/// triangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedFragmentBlendParams {
    /// `crate::blend::BlendModeState::cycle_count()`: `0` (Copy/Fill
    /// bypass), `1` (OneCycle), or `2` (TwoCycle).
    pub cycle_count: u8,
    /// Cycle 0's four selectors, meaningful only when `cycle_count >= 1`.
    pub cycle0: crate::blend::ResolvedBlendCycle,
    /// Cycle 1's four selectors, meaningful only when `cycle_count == 2`.
    pub cycle1: crate::blend::ResolvedBlendCycle,
    /// `G_SETBLENDCOLOR`, read whenever an active cycle's `P`/`M` selects
    /// [`crate::blend::BlendColorInput::Blend`]. Not an `Option`: the RDP
    /// register always holds a value, zero until the guest writes one (see
    /// `crate::state::RdpState`'s constant-color field doc).
    pub blend_color: Color4,
    /// `G_SETFOGCOLOR`, read whenever an active cycle's `P`/`M` selects
    /// [`crate::blend::BlendColorInput::Fog`] or `A` selects
    /// [`crate::blend::BlendAlphaInput::Fog`]. Same power-on-register
    /// reasoning as `blend_color`.
    pub fog_color: Color4,
    /// Framebuffer-blend Slice B: `true` when this fixture's active cycle(s)
    /// select [`crate::blend::BlendColorInput::Framebuffer`] on `P` or `M`
    /// -- computed once in `production.rs`'s `draw_admitted_triangles` from
    /// the same selectors `cycle0`/`cycle1` above already carry, not
    /// re-derived here. Never `true` together with an active cycle whose `B`
    /// selects `FramebufferAlpha` reaching this struct at all -- that
    /// combination is rejected by `production.rs` before construction (see
    /// `ResolvedBlendCycle::requires_framebuffer_alpha`).
    pub reads_framebuffer_color: bool,
}

impl ResolvedFragmentBlendParams {
    /// The Copy/Fill bypass value (`cycle_count == 0`): `blend_fragment_cycle_fn`
    /// returns `src` unchanged for this value, matching the pipeline's prior
    /// `blend: None` no-op exactly (module doc, byte-identical-output
    /// regression bar). This crate's own fixtures reuse this constant as
    /// their no-blend default, the same "regression-guard default every
    /// existing test reuses unmodified" convention already established for
    /// `coverage_destination: Full`/`image_read_enabled: false`.
    #[cfg(test)]
    pub const NO_OP: Self = Self {
        cycle_count: 0,
        cycle0: crate::blend::ResolvedBlendCycle {
            p: crate::blend::BlendColorInput::Combined,
            a: crate::blend::BlendAlphaInput::Combined,
            m: crate::blend::BlendColorInput::Combined,
            b: crate::blend::BlendBInput::Zero,
        },
        cycle1: crate::blend::ResolvedBlendCycle {
            p: crate::blend::BlendColorInput::Combined,
            a: crate::blend::BlendAlphaInput::Combined,
            m: crate::blend::BlendColorInput::Combined,
            b: crate::blend::BlendBInput::Zero,
        },
        blend_color: Color4::from_wire(0),
        fog_color: Color4::from_wire(0),
        reads_framebuffer_color: false,
    };
}

/// Serializes the fragment shader's `FragmentBlendParams` uniform
/// (`shaders/triangle_pipeline_fragment.wgsl`): `cycle_count` at bytes 0..4,
/// cycle 0's `p/a/m/b` at bytes 4..20, cycle 1's `p/a/m/b` at bytes 20..36
/// (each wire-numbered exactly as `shaders/blend_fragment_fn.wgsl`'s header
/// documents; `cycle1`'s bytes are zero and unread by the shader when
/// `cycle_count < 2`, matching `blend_fragment_cycle_fn`'s own
/// `cycle_count == 2u` gate), `has_framebuffer_color`
/// (`params.reads_framebuffer_color` as `0`/`1`, the former `_reserved_0`)
/// at bytes 36..40, `row_stride_words` (the caller-supplied value, the
/// former `_reserved_1`) at bytes 40..44, bytes 44..48 left zero
/// (`_reserved_2`, unused by this card), `blend_color` at bytes 48..64 and
/// `fog_color` at bytes 64..80 (both `Color4::normalized()`, matching
/// `fragment_material_params_bytes`'s own normalization convention). `None`
/// (no `SetBlendColor`/`SetFogColor` before this triangle) serializes as
/// all-zero, exactly like `fragment_material_params_bytes`'s own `None`
/// handling -- this is safe here because the caller (`production.rs`) has
/// already rejected, before this function ever runs, any admitted triangle
/// whose active cycle selectors actually need the missing register (see
/// `ResolvedFragmentBlendParams`'s own doc).
///
/// `row_stride_words` must be `padded_bytes_per_row / 4` (the caller's own
/// already-computed value at snapshot-creation time in `submit_triangles`),
/// never re-derived from `params`/`fixture.extent.width` here -- the row-
/// stride correctness fix (this card) depends on there being exactly one
/// source of "width" for this value, not two that can silently disagree.
pub(super) fn fragment_blend_params_bytes(
    params: ResolvedFragmentBlendParams,
    row_stride_words: u32,
) -> [u8; BLEND_PARAMS_BYTES as usize] {
    let mut bytes = [0u8; BLEND_PARAMS_BYTES as usize];
    bytes[0..4].copy_from_slice(&u32::from(params.cycle_count).to_le_bytes());
    bytes[4..8].copy_from_slice(&blend_color_input_wire(params.cycle0.p).to_le_bytes());
    bytes[8..12].copy_from_slice(&blend_alpha_input_wire(params.cycle0.a).to_le_bytes());
    bytes[12..16].copy_from_slice(&blend_color_input_wire(params.cycle0.m).to_le_bytes());
    bytes[16..20].copy_from_slice(&blend_b_input_wire(params.cycle0.b).to_le_bytes());
    bytes[20..24].copy_from_slice(&blend_color_input_wire(params.cycle1.p).to_le_bytes());
    bytes[24..28].copy_from_slice(&blend_alpha_input_wire(params.cycle1.a).to_le_bytes());
    bytes[28..32].copy_from_slice(&blend_color_input_wire(params.cycle1.m).to_le_bytes());
    bytes[32..36].copy_from_slice(&blend_b_input_wire(params.cycle1.b).to_le_bytes());
    bytes[36..40].copy_from_slice(&u32::from(params.reads_framebuffer_color).to_le_bytes());
    bytes[40..44].copy_from_slice(&row_stride_words.to_le_bytes());
    // bytes[44..48] left zero: _reserved_2.
    let blend_color = params.blend_color.normalized();
    let fog_color = params.fog_color.normalized();
    bytes[48..64].copy_from_slice(&bytemuck_f32x4(blend_color));
    bytes[64..80].copy_from_slice(&bytemuck_f32x4(fog_color));
    bytes
}

/// `RasterParams.resolution`/`screenScale`/`screenOffset`, matching the
/// vertex shader's `RasterParams` uniform (`shaders/triangle_pipeline_vertex.wgsl`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TriangleRasterParams {
    pub resolution: [f32; 2],
    pub screen_scale: [f32; 2],
    pub screen_offset: [f32; 2],
}

impl TriangleRasterParams {
    pub(super) fn to_bytes(self) -> [u8; RASTER_PARAMS_BYTES as usize] {
        let mut bytes = [0u8; RASTER_PARAMS_BYTES as usize];
        bytes[0..8].copy_from_slice(&bytemuck_f32x2(self.resolution));
        bytes[8..16].copy_from_slice(&bytemuck_f32x2(self.screen_scale));
        bytes[16..24].copy_from_slice(&bytemuck_f32x2(self.screen_offset));
        // bytes[24..32] left zero: WGSL struct pads to a 16-byte multiple
        // (two trailing f32 reserved fields), matching `RasterParams`'s
        // `reserved_0`/`reserved_1`.
        bytes
    }
}

/// Serializes the vertex shader's `RasterParams` uniform with `is_rect`
/// folded into `reserved_0` (bytes 24..28) -- the seam between
/// `TriangleFixture.is_rect` and the bytes the GPU actually receives; see
/// `shaders/triangle_pipeline_vertex.wgsl`'s `is_rect` gate.
pub(super) fn raster_params_bytes(
    params: TriangleRasterParams,
    is_rect: bool,
) -> [u8; RASTER_PARAMS_BYTES as usize] {
    let mut bytes = params.to_bytes();
    bytes[24..28].copy_from_slice(&u32::from(is_rect).to_le_bytes());
    // bytes[28..32] left zero: WGSL struct pads to a 16-byte multiple (one
    // trailing f32 reserved field), matching `RasterParams`'s `reserved_1`.
    bytes
}

/// Small fixed render target extent (port card §3: "propose 8x8 or 16x16").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TriangleTargetExtent {
    pub width: u32,
    pub height: u32,
}

/// One fixed-fixture triangle submission: three vertices, the raster
/// screen-transform uniform, the fragment stage's caller-supplied literal
/// `CombineParams` (no `SetCombine` decode in this slice -- port card §3
/// step 3), and this triangle's own committed-TMEM texture-sample inputs
/// (published committed-TMEM textured-draw card §2/§3): the byte-projected
/// physical TMEM snapshot this draw samples against, and the bound tile's
/// `TileBindingParams` (or [`TileBindingParams::unbound`] when the triangle
/// carries no real tile snapshot -- e.g. the flat-colored fixed fixtures
/// this file's own tests still construct for the non-textured cases).
/// `alpha_compare_mode`/`blend_color` (alpha-compare production card §3b)
/// feed the real post-combiner `fs_main` discard gate -- `alpha_compare_mode`
/// must already be `None` or `Threshold`; `Reserved`/`Dither` are rejected
/// before a triangle ever reaches this struct (retrieval-time panic, see
/// `raw_dpc::triangle_draw_data`/`production.rs`'s `PlanCollector`).
/// `depth_compare_enabled`/`depth_update_enabled` (production depth-slice
/// task card, `Z_CMP`/`Z_UPD` pipeline-variant depth gating) are
/// `OtherMode::depth_compare_enabled()`/`depth_update_enabled()` verbatim --
/// this draw's two bits selecting one of the four precreated
/// `TrianglePipelineRenderer::pipelines` variants (see
/// [`super::depth_pipeline_index`]), not new arithmetic. `(true, true)` reduces to
/// the pipeline's prior sole `Less`/write-always state.
/// `coverage_destination`/`image_read_enabled`/`force_blend`/
/// `antialias_enabled`/`coverage_times_alpha`/`alpha_coverage_select`
/// (production coverage node 1) are `OtherMode`'s six coverage-related bits
/// verbatim -- `Save`, and `Clamp`/`Wrap` with `image_read_enabled` set,
/// retrieval-time-panic before this fixture ever reaches the GPU (see
/// [`fragment_coverage_params_bytes`]); this pipeline's `Full`/no-image-read
/// subset otherwise passes through unmodified.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TriangleFixture {
    pub vertices: [RasterVertex; 3],
    pub raster_params: TriangleRasterParams,
    pub combine_params: CombineParams,
    pub extent: TriangleTargetExtent,
    pub tmem: TmemGpuProjection,
    pub tile_binding: TileBindingParams,
    pub point_sampling: bool,
    pub alpha_compare_mode: AlphaCompare,
    pub blend_color: Color4,
    pub env_color: Color4,
    pub prim_color: PrimColor,
    /// Production blend wiring slice 1: the admitted-subset resolved
    /// blend-cycle parameters this triangle's real `OtherMode` decoded to.
    /// Always present (never `Option`) -- a `cycle_count == 0` value (built
    /// from `BlendModeState::cycle_count()`'s own Copy/Fill short-circuit)
    /// is a legitimate, common admitted value, not an absence.
    pub blend_params: ResolvedFragmentBlendParams,
    pub depth_compare_enabled: bool,
    pub depth_update_enabled: bool,
    pub coverage_destination: CoverageDestination,
    pub image_read_enabled: bool,
    pub force_blend: bool,
    pub antialias_enabled: bool,
    pub coverage_times_alpha: bool,
    pub alpha_coverage_select: bool,
    /// `true` for a `TextureRectangle`/`TextureRectangleFlip`-sourced
    /// triangle; gates the vertex shader's RDP-screen-to-NDC transform off
    /// (see `shaders/triangle_pipeline_vertex.wgsl`'s `is_rect` gate) since
    /// a rectangle's six vertices are already fixed NDC corners.
    pub is_rect: bool,
    /// Presentation-raster resampling for point-sampled draws. Every guest
    /// and single-sample path leaves it `Off`.
    pub sprite_filter: crate::PresentationSpriteFilter,
}

/// Converts one admitted raw-DPC triangle draw's own arguments (vertices,
/// `OtherMode`, combine/tile/tmem state, per-draw viewport-derived raster
/// params) into a [`TriangleFixture`], applying the same field-by-field
/// mapping `TrianglePipelineRenderer::submit_admitted_triangle` used to
/// build its single fixture before delegating to `TrianglePipelineRenderer::submit_triangle`
/// -- the sole conversion this crate uses both for that one-triangle path
/// and for `production.rs`'s `draw_admitted_triangles`, which must collect
/// one [`TriangleFixture`] per draw into a `Vec` and submit them all through
/// one [`super::TrianglePipelineRenderer::submit_triangles`] call so a multi-
/// triangle primitive (e.g. a `TextureRectangle`'s two triangles) lands in
/// one shared render pass instead of each triangle re-clearing the target.
#[allow(clippy::too_many_arguments)]
pub(crate) fn admitted_triangle_fixture(
    vertices: [NeutralTriangleVertex; 3],
    other_mode: OtherMode,
    combine_params: CombineParams,
    raster_params: TriangleRasterParams,
    extent: TriangleTargetExtent,
    tmem: TmemGpuProjection,
    tile_binding: TileBindingParams,
    blend_color: Color4,
    env_color: Color4,
    prim_color: PrimColor,
    blend_params: ResolvedFragmentBlendParams,
    is_rect: bool,
) -> TriangleFixture {
    let alpha_compare_mode = match other_mode.alpha_compare() {
        mode @ (AlphaCompare::None | AlphaCompare::Threshold) => mode,
        unsupported @ AlphaCompare::Dither => unreachable!(
            "admitted_triangle_fixture received alpha-compare mode {unsupported:?}, which must \
             have been rejected at retrieval time before reaching the pipeline"
        ),
    };
    let samples_texels = other_mode.cycle_type() == crate::CycleType::Copy
        || combine_params.references_texels_in_first_cycle();
    if fn64_diag::armed() && samples_texels && tmem.tile_footprint_has_unwritten(tile_binding) {
        fn64_diag::hit(fn64_diag::Kind::NeverWritten, "tmem.gpu_tile_footprint");
    }
    TriangleFixture {
        vertices: vertices.map(neutral_vertex_to_raster_vertex),
        raster_params,
        combine_params,
        extent,
        tmem,
        tile_binding,
        alpha_compare_mode,
        point_sampling: other_mode.texture_filter() == crate::state::TextureFilter::Point,
        blend_color,
        env_color,
        prim_color,
        blend_params,
        depth_compare_enabled: other_mode.depth_compare_enabled(),
        depth_update_enabled: other_mode.depth_update_enabled(),
        coverage_destination: other_mode.coverage_destination(),
        image_read_enabled: other_mode.image_read_enabled(),
        force_blend: other_mode.force_blend(),
        antialias_enabled: other_mode.antialias_enabled(),
        coverage_times_alpha: other_mode.coverage_times_alpha(),
        alpha_coverage_select: other_mode.alpha_coverage_select(),
        is_rect,
        sprite_filter: crate::PresentationSpriteFilter::Off,
    }
}

/// Pure precondition check for [`super::TrianglePipelineRenderer::submit_triangles`]:
/// rejects a zero-width or zero-height target before any device work
/// (buffer/texture creation) happens. Factored out so this rejection is
/// independently testable without a device.
pub(super) const fn validate_triangle_extent(
    extent: TriangleTargetExtent,
) -> Result<(), TrianglePipelineError> {
    if extent.width == 0 || extent.height == 0 {
        return Err(TrianglePipelineError::ZeroExtent {
            width: extent.width,
            height: extent.height,
        });
    }
    Ok(())
}

/// `OtherMode` this slice's fixed fixture always uses: wire `(0, 0)` decodes
/// to `CycleType::OneCycle` (see `state.rs`'s wire-decode table) with
/// `primitive_depth_source()` and `force_blend()` both false -- no Z-override
/// branch, no blend-force -- matching the restriction set (§3) without
/// invoking `blend.rs`'s runtime OtherMode dispatch for this slice (see
/// module doc's blend-no-op note).
#[cfg(test)]
pub const fn fixed_fixture_other_mode() -> OtherMode {
    OtherMode::from_wire(0, 0)
}

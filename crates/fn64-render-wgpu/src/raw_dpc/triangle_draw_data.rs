//! Draw-state snapshots and wire adapters used by the production plan walk.

use fn64_render::{NeutralTriangleVertex, RectViewportPixels, TriangleSource};

use crate::state::{Color4, OtherMode, PrimColor, PrimDepth};
use crate::targets::RdpScissorRect;
use crate::tmem::TileBindingParams;
use crate::{CombineParams, RasterVertex};

/// Field-by-field adapter from the sealed plan's decoded triangle-vertex
/// shape to the real pipeline's `VertexInput` layout
/// (`triangle_pipeline_vertex.wgsl`'s `{position, uv, color}`). No
/// transformation of any kind -- `position` is the raw RDP screen-pixel
/// `x`/`y`/`z`/`w` the vertex shader itself converts to NDC (see
/// `triangle_pipeline_vertex.wgsl`'s own module doc); this function performs
/// none of that conversion.
pub const fn neutral_vertex_to_raster_vertex(vertex: NeutralTriangleVertex) -> RasterVertex {
    RasterVertex {
        position: [vertex.x, vertex.y, vertex.z, vertex.w],
        uv: vertex.texcoord,
        color: vertex.color,
    }
}

/// Loud, named absence: a triangle at plan-order index `triangle_index` was
/// visited before this plan's own first [`fn64_render::RdpStateCommand::SetOtherMode`]
/// or [`fn64_render::RdpStateCommand::SetCombine`] and neither register had a carry-in value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissingTriangleDrawState {
    NoOtherMode { triangle_index: usize },
    NoCombine { triangle_index: usize },
}

impl core::fmt::Display for MissingTriangleDrawState {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (missing, triangle_index) = match self {
            Self::NoOtherMode { triangle_index } => ("SetOtherMode", *triangle_index),
            Self::NoCombine { triangle_index } => ("SetCombine", *triangle_index),
        };
        write!(
            formatter,
            "triangle #{triangle_index} (plan order) was visited before this plan's own first \
             {missing} command; a triangle draw cannot retrieve real state that was never \
             admitted at its own stream position"
        )
    }
}

impl std::error::Error for MissingTriangleDrawState {}

/// One admitted triangle's vertices plus the `OtherMode`/`CombineParams`/
/// tile binding current at ITS OWN stream position in the sealed plan --
/// never a whole-plan-final value, which would let a later `SetOtherMode`/
/// `SetCombine`/`SetTile`/`SetTileSize` retroactively change an earlier
/// triangle's draw state. The binding comes from the tile named by the
/// command's wire words, and is [`TileBindingParams::unbound`] if either its
/// descriptor or size is missing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetrievedTriangleDraw {
    pub vertices: [NeutralTriangleVertex; 3],
    /// Which wire command admitted this triangle -- see
    /// [`fn64_render::TriangleSource`].
    pub source: TriangleSource,
    /// Pixel-space viewport override for a `TextureRectangle`-sourced
    /// triangle; `None` for `TriangleSource::RawTriangle`.
    pub viewport: Option<RectViewportPixels>,
    pub other_mode: OtherMode,
    pub combine_params: CombineParams,
    pub tile_binding: TileBindingParams,
    /// `G_SETBLENDCOLOR` current at this triangle's own stream position --
    /// unconditionally tracked (mirrors `env_color`/`prim_color`'s
    /// command-time-snapshot pattern), since both alpha-compare's
    /// `Threshold` mode and the production blend-cycle wiring
    /// (`BlendColorInput::Blend`) independently need the real register
    /// value; each consumer validates presence only when its own
    /// selector/mode requires it (alpha-compare's `Threshold` gate at
    /// retrieval time; blend-cycle's `BlendColorInput::Blend`/
    /// `BlendAlphaInput`-independent gate at draw-submission time) rather
    /// than this struct duplicating one register behind two fields.
    pub blend_color: Color4,
    /// `G_SETENVCOLOR` current at this triangle's own stream position --
    /// mirrors `blend_color`'s same command-time-snapshot pattern,
    /// unconditionally tracked.
    pub env_color: Color4,
    /// `G_SETPRIMCOLOR` current at this triangle's own stream position --
    /// mirrors `env_color` exactly.
    pub prim_color: PrimColor,
    /// `G_SETFOGCOLOR` current at this triangle's own stream position --
    /// mirrors `blend_color`/`env_color`/`prim_color` exactly. Needed by
    /// the production blend-cycle wiring whenever a resolved cycle's `P`/
    /// `M` selects [`crate::blend::BlendColorInput::Fog`] or its `A`
    /// selects [`crate::blend::BlendAlphaInput::Fog`].
    pub fog_color: Color4,
    /// `G_SETSCISSOR` current at this triangle's own stream position, as
    /// the quarter-pixel rect the wire carries -- the same
    /// command-time-snapshot pattern as `blend_color`/`env_color`/
    /// `prim_color`/`fog_color`, and for the same reason: one packet can
    /// carry several rectangles under different scissors, so the walk's
    /// running final value would clip the earlier ones with the later
    /// one's rect.
    ///
    /// `None` means this plan issued no `SetScissor` before this triangle.
    /// It is deliberately NOT defaulted to the full framebuffer here: the
    /// consumer, not this collector, owns the fallback, because only the
    /// consumer knows the target extent that fallback has to be. See
    /// `production.rs`'s texrect submission for where it is supplied.
    pub scissor: Option<RdpScissorRect>,
    /// `G_SETPRIMDEPTH` current at this triangle's own stream position --
    /// the same command-time-snapshot pattern as the color registers. The
    /// CPU raster path's z-compare reads this as the fragment depth under
    /// `G_ZS_PRIM` (`OtherMode::primitive_depth_source()`); `None` means no
    /// `SetPrimDepth` preceded this triangle, in which case a G_ZS_PRIM
    /// z-compared draw has no primitive depth to compare and the consumer
    /// falls back to painter's order (documented at the depth-test site).
    pub prim_depth: Option<PrimDepth>,
}

/// The tile index a draw names in its OWN wire word.
///
/// A raw triangle names its tile in word 0 bits 18:16 -- the field
/// `RawTriangle::decode` reads (`triangle.rs:183`). A texture rectangle
/// names its own in word 1 bits 26:24. RT64 honours the draw's tile the
/// same way: `drawTris` assigns `drawCall.textureTile = tile`
/// (`rt64_rdp.cpp:1088-1097`).
///
/// Falls back to 0 only when the words are absent, which a decoded command
/// never is -- the fallback exists so a malformed fixture binds the default
/// tile rather than panicking mid-walk.
pub fn bound_tile_index(source: TriangleSource, raw_words: &[u32]) -> usize {
    match source {
        TriangleSource::TextureRectangle => raw_words
            .get(1)
            .map(|word| ((word >> 24) & 0x7) as usize)
            .unwrap_or(0),
        TriangleSource::RawTriangle => raw_words
            .first()
            .map(|word| ((word >> 16) & 0x7) as usize)
            .unwrap_or(0),
    }
}

/// Hardware 10.2 tile-size register write performed by `LoadTile` and
/// `LoadTlut` (`TmemState::commit_load` writes the same bounds on the decode
/// side). `LoadBlock` carries `(texels - 1, dxt)`
/// rather than 10.2 tile coordinates, so it returns `None` here to avoid
/// clobbering a prior `SetTileSize` on the same tile.
pub fn tmem_load_tile_size(
    load: &fn64_render::TmemLoadSemantics,
) -> Option<fn64_render::NeutralTileSize> {
    match load.kind() {
        fn64_render::TmemLoadKind::Block { .. } => None,
        fn64_render::TmemLoadKind::Tile { bounds }
        | fn64_render::TmemLoadKind::Tlut { bounds, .. } => Some(bounds),
    }
}

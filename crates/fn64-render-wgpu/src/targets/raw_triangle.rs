//! The CPU rasterizer for one opaque, untextured raw RDP triangle -- shaded
//! or flat -- producing the same [`CompletedColorTargetWrite`] the fill and
//! texrect executors produce.
//!
//! # Why a CPU rasterizer and not the GPU one
//!
//! `docs/rt64/RT64-TRIANGLE-WRITEBACK.md` records the fork and the disproofs. In
//! short: the guest-visible path has no GPU in it. `ColorTargetRegistry`'s
//! `device_bytes` is a CPU `Vec<u8>`, `draw_admitted_triangles` refuses
//! without an adapter, and `TriangleDrawOutput` is `Rgba8Unorm` at a
//! `RenderConfig` extent while the guest framebuffer is RGBA16 at a
//! `SetColorImage` one. Routing the GPU raster back would requantize
//! invented content across a stride nothing checks, and would make every
//! guest-visible claim adapter-conditional. So a raw triangle gets the same
//! CPU seam the texrect already has.
//!
//! # Parallel scanlines
//!
//! A depth-free triangle over at least 16 contiguous rows and 8,192 declared
//! pixels runs its rows as eight-row bands, drained by the calling thread
//! with help from [`band_pool`]'s dedicated `USER_INITIATED` workers. Each
//! band runs the same per-draw path a whole
//! draw takes (span program first, scalar loop otherwise) with its first
//! guest row as its base, and all bands finish before the next command can
//! observe the target. Rows carry no state across a row boundary, so the
//! bytes and hidden coverage are the inline lane's. A band error is
//! re-derived by the inline lane so the reported pixel is the first one in
//! scan order. Smaller draws, depth-bearing draws and combiner census runs
//! stay inline. Absent or `FN64_PARALLEL_RASTER=1` enables the band lane;
//! `FN64_PARALLEL_RASTER=0` keeps every draw inline as the same-binary
//! control, and every other value traps rather than silently changing the
//! lane.
//!
//! # Draw census
//!
//! `FN64_DRAW_CENSUS=1` times the raster call and aggregates successful draws
//! by complete resolved combiner/other-mode state and structural flags. It
//! reports a bounded top twelve every 25,000 draws. The switch is diagnostic
//! only and absent by default; its disabled hot-path cost is one cached branch
//! per draw, never a clock read, allocation, lock, or per-pixel operation.
//!
//! # What this executor is, and is not
//!
//! It executes all eight raw RDP triangle opcodes (`0x08..=0x0f`: flat,
//! shaded, textured, and depth-bearing combinations) in non-Fill cycle, drawn
//! through the latched combiner, blender, and depth mode. Shade, perspective
//! or affine texture S/T/W, and pixel Z planes are interpolated per pixel
//! through [`triangle_span::AttributeSpanRow`].
//!
//! # Per-pixel LOD
//!
//! A textured triangle with `G_TL_LOD`, or a two-cycle program whose C slot
//! reads `LOD_FRACTION`, runs [`lod`]'s port of paraLLEl-RDP's
//! `compute_lod_2cycle` when its program reads a texel or `LOD_FRACTION`:
//! each pixel picks its own tile0/tile1 pair from the triangle's eight-tile
//! table and feeds its own `LOD_FRACTION` to the combiner. Clamp, sharpen
//! and detail modes are admitted, and `Texel1` under `G_TL_LOD` with them
//! (texture rectangles still refuse it). A program reading `LOD_FRACTION`
//! and no texel gets the fraction from the S/T/W planes alone. Every tile,
//! the base included, is resolved per pixel, so an undefined tile counts its
//! power-on diag only when a pixel selects it. Still refused by name:
//! the reserved detail encoding 3 (`ReservedTextureDetail`) and a one-cycle
//! `LOD_FRACTION` read without `G_TL_LOD`. These triangles always take the
//! CPU raster: the GPU raster lowering marks them `TriangleLodStage`
//! ineligible.
//!
//! `crate::raw_dpc::raw_triangle_is_executable` is the decoder-side twin of
//! that admission, and the two must stay aligned: declaring a row this
//! executor cannot fill is worse than declaring none, because
//! `fill_completed_writes` slices the full-extent buffer for every declared
//! range without checking the raster touched it.
//!
//! # Coverage is a superset in exactly one direction
//!
//! The journal declares whole `[x0, x1)` runs per scanline, because a
//! `ResourceAccess` is a byte range and cannot express "these pixels within
//! the range". A pixel at either end of that run may have zero subpixel
//! coverage. That is safe because this executor LEAVES such a pixel holding
//! the resident's own current byte -- it is skipped, not painted -- so the
//! declared range's content is always real, current content rather than
//! stale bytes from a generation the accumulator moved past, and the
//! triangle's colour never lands outside the triangle. See
//! [`raster_triangle`]'s loop and
//! `a_declared_pixel_with_no_subpixel_coverage_is_not_painted`.

use std::borrow::Cow;
use std::sync::OnceLock;

use super::fragment::{
    admitted_cycle_evaluation, blend_state_reads_shade_alpha, combine_one_texel,
    combine_one_texel_prepared_two_cycle, require_blendable_mode_for, BlendShadeAlphaSource,
    CombinerPrimitive, CombinerTileUsage, DitherSample, LodFractionSource,
    PreparedFragmentTerminal, TexrectBlendRegisters, TexrectCombinerEvaluation,
    TexrectExecutionError, TexrectFragmentStages, TexrectShading, TexrectTileBinding,
};
#[cfg(test)]
use super::fragment::{
    blend_and_write_pixel, blend_and_write_pixel_with_coverage, require_blendable_mode,
};
use super::{
    CandidateColorTarget, ColorCoverageState, ColorTargetFormat, CompletedColorTargetWrite,
    DeviceColorBytes, TargetError, TargetRectangle,
};
use crate::blend::{BlendAlphaInput, BlendBInput, BlendColorInput, ResolvedBlendCycle};
use crate::combiner::{
    AlphaInput, AlphaInputSlot, ColorInput, ColorInputSlot, PreparedCombiner,
    PreparedTwoCycleCombiner,
};
use crate::raw_dpc::{triangle_span, RawTriangle};
use crate::state::{
    AlphaCompare, AlphaDither, CoverageDestination, DepthMode, PrimDepth, RgbDither,
};
use crate::tmem::{
    PointSampleCoordinates, PointSampleRequest, PreparedTextureSampler, TextureCoordinateS10_5,
    TmemFirstRowParity,
};
use crate::{CombineParams, CycleType, OtherMode, TextureLutMode, TmemByteSource};

pub(crate) mod band_pool;
mod closed_programs;
pub(crate) mod lod;
#[cfg(test)]
mod prepared;
mod span_programs;
use closed_programs::{ClosedShadeReads, ShadePassthroughProgram, SourceOverProgram};
pub(crate) use lod::{triangle_runs_lod_stage, TriangleTileTable};
use lod::{LodInput, LodRaster, LodStage};
#[cfg(test)]
pub(crate) use prepared::PreparedRawTriangleCheckpointPatch;
// execute_prepared_raw_triangle_row_bin_prefix/PreparedRawTriangleRaster's one
// production caller (acff_row_bins.rs) was deleted as a disproved experiment
// (4a99af32, 5632b779; see production.rs history) -- only this crate's own
// raw_triangle tests (row_command_bins.rs) use them now.
#[cfg(test)]
pub(crate) use prepared::{
    execute_prepared_raw_triangle_row_bin_prefix, execute_prepared_raw_triangle_row_bins,
    PreparedRawTriangleRaster,
};

/// One RDP depth-memory cell of the CPU raster path's depth accumulator: the
/// 18-bit working Z and the stored four-bit DeltaZ exponent, exactly the pair
/// [`crate::depth_mode::relations`] compares against. Seeded from durable
/// [`crate::targets::RdramDepthBuffers`] or resident/in-packet color fills
/// targeting the bound `SetZImage` address (defaulting to `(0, 0)` only when
/// no RDP target has written that address yet).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DepthCell {
    pub z: u32,
    pub dz: u8,
    pub source: DepthCellSource,
}

/// The write that produced a [`DepthCell`], which decides whether guest RDRAM
/// may take the cell's value. Only a `Z_UPD` fragment yields a drawn cell.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DepthCellSource {
    /// Unpacked from colour-image bytes, or the zero stand-in for memory no RDP
    /// write has touched. The colour path owns the guest bytes.
    Image = 0,
    /// Drawn, and newer than guest RDRAM.
    DrawnPending = 1,
    /// Drawn and copied to guest RDRAM. Still newer than any colour resident
    /// holding the same halfword.
    DrawnSynced = 2,
    /// Overwritten by a colour write whose bytes are still on the GPU. Its
    /// readback supplies the value; every depth seed materializes that first.
    AwaitsColor = 3,
}

impl DepthCell {
    pub(crate) const ZERO: Self = Self::image(0, 0);

    pub const fn image(z: u32, dz: u8) -> Self {
        Self {
            z,
            dz,
            source: DepthCellSource::Image,
        }
    }

    /// The cell a passing `Z_UPD` fragment stores, quantized as the RDP does.
    pub(crate) fn drawn(fragment_z: u32, fragment_dz: u16) -> Self {
        Self {
            z: crate::depth_mode::decode_z(crate::depth_mode::encode_z(fragment_z)),
            dz: crate::depth_mode::encode_delta_z(fragment_dz),
            source: DepthCellSource::DrawnPending,
        }
    }

    pub(crate) const fn is_drawn(self) -> bool {
        matches!(
            self.source,
            DepthCellSource::DrawnPending | DepthCellSource::DrawnSynced
        )
    }

    pub(crate) const fn is_pending(self) -> bool {
        matches!(self.source, DepthCellSource::DrawnPending)
    }

    pub(crate) const fn synced(self) -> Self {
        match self.source {
            DepthCellSource::DrawnPending => Self {
                source: DepthCellSource::DrawnSynced,
                ..self
            },
            DepthCellSource::Image
            | DepthCellSource::DrawnSynced
            | DepthCellSource::AwaitsColor => self,
        }
    }

    /// The CPU-visible halfword; the low two delta-Z bits live in hidden RDRAM.
    pub(crate) fn visible_bytes(self) -> [u8; 2] {
        ((crate::depth_mode::encode_z(self.z) << 2) | (u16::from(self.dz >> 2) & 0x3)).to_be_bytes()
    }
}

/// The depth memory one draw may reach. A draw without `Z_UPD` holds a shared
/// borrow, so it cannot change a cell.
pub enum DepthCells<'a> {
    ReadOnly(&'a [DepthCell]),
    ReadWrite(&'a mut [DepthCell]),
}

impl DepthCells<'_> {
    // N64brew, RDRAM Interface: unmapped reads return zero, writes disappear.
    pub(super) fn read(&self, pixel: usize) -> DepthCell {
        self.get(pixel).copied().unwrap_or(DepthCell::ZERO)
    }

    pub(super) fn store(&mut self, pixel: usize, value: DepthCell) {
        if let Self::ReadWrite(cells) = self {
            if let Some(cell) = cells.get_mut(pixel) {
                *cell = value;
            }
        }
    }
}

impl core::ops::Deref for DepthCells<'_> {
    type Target = [DepthCell];

    fn deref(&self) -> &[DepthCell] {
        match self {
            Self::ReadOnly(cells) => cells,
            Self::ReadWrite(cells) => cells,
        }
    }
}

/// Counts one wrapping `ZMODE_INTER` fragment written without the hardware's
/// interpenetration coverage adjustment, which no public source specifies
/// (`docs/HARDWARE-AMBIGUITY.md` entry 9).
pub(crate) fn count_unadjusted_interpenetration() {
    fn64_diag::hit(fn64_diag::Kind::Unmodeled, "rdp.zmode_inter_cvg_unadjusted");
}

/// The z-buffer wiring one raw-triangle draw carries into the raster loop.
///
/// Overlapping triangles at different depths resolve per `SetOtherMode`'s
/// `z_compare_en` / `z_update_en` / `z_mode` / `z_source_sel` bits, using
/// either the triangle's interpolated Q16.16 Z plane (`G_ZS_PIXEL`) or staged
/// `SetPrimDepth` (`G_ZS_PRIM`). Depth cells persist across draws in one
/// packet's schedule and across packets/task-batch runs via
/// `ColorTargetRegistry`'s copy-on-write `RdramDepthBuffers` sidecar.
///
/// Comparison dispatches through [`crate::depth_mode::depth_mode_decision`]
/// across all four `DepthMode` variants (`Opaque`, `Interpenetrating`,
/// `Translucent`, `Decal`) with `IM_RD` coverage-wrap awareness. A wrapping
/// `ZMODE_INTER` fragment in front and `farther` is written without the
/// unpublished interpenetration coverage adjustment and counted
/// ([`count_unadjusted_interpenetration`]; `docs/HARDWARE-AMBIGUITY.md`
/// entry 9).
pub struct RawTriangleDepth<'a> {
    /// The per-pixel depth accumulator, indexed by `row.y * width + x` -- the
    /// same index the colour write uses. It holds every row resident in RDRAM,
    /// which can be fewer than the colour target's. `ReadWrite` is
    /// `OtherMode`'s `Z_UPD`: commit the passing fragment's Z to the cell.
    pub cells: DepthCells<'a>,
    /// `OtherMode`'s `Z_CMP`: gate the colour write on the depth compare.
    pub compare: bool,
    /// `OtherMode`'s `ZMODE_*` (bits 10:11): selects the compare relation.
    pub mode: DepthMode,
    /// `OtherMode`'s `G_MDSFT_ZSRCSEL`: `true` = `G_ZS_PRIM` (fragment Z is
    /// the staged `SetPrimDepth`), `false` = `G_ZS_PIXEL` (fragment Z is the
    /// triangle's own depth coefficient block).
    pub source_is_primitive: bool,
    /// The staged `SetPrimDepth`, consulted only under `G_ZS_PRIM`.
    pub prim_depth: Option<PrimDepth>,
}

#[derive(Clone, Copy)]
enum TriangleDepthSource {
    Primitive(u32, u16),
    PixelPlane {
        plane: triangle_span::AttributePlane,
        delta_z: u16,
    },
}

impl RawTriangleDepth<'_> {
    /// Resolves this draw's depth source once per triangle: either `G_ZS_PRIM`
    /// (`SetPrimDepth`'s 15-bit Z widened to 18-bit 15.3 working Z plus its
    /// primitive DeltaZ) or `G_ZS_PIXEL` (the triangle's Q16.16 Z plane and
    /// `DeltaZpix = |dZ/dx| + |dZ/dy|` in 15.3 working units).
    fn source(&self, triangle: &RawTriangle) -> Option<TriangleDepthSource> {
        if self.source_is_primitive {
            let prim = self.prim_depth?;
            Some(TriangleDepthSource::Primitive(
                u32::from(prim.z() & 0x7fff) << 3,
                prim.dz(),
            ))
        } else {
            let words = triangle.depth()?;
            let plane = triangle_span::depth_plane(words);
            let delta_z = triangle_span::depth_delta_z(plane);
            Some(TriangleDepthSource::PixelPlane { plane, delta_z })
        }
    }
}

/// The TMEM binding one TEXTURED raw triangle samples through: the tile pair
/// current at its own stream position, the TMEM image that position observes,
/// and the TLUT mode its `SetOtherMode` selected.
///
/// **The image is selected by the caller, never by this module.** It is the
/// SAME `TexrectTmemSource::Pending` / `prefix_before` selection
/// `execute_scheduled_texrect` makes -- see `production.rs`'s schedule loop
/// -- passed in already resolved. Reimplementing that rule here would give a
/// packet's triangles and its texrects two answers to "which load did this
/// draw see", and within one packet TMEM is not one image: WM2000's measured
/// sixth packet interleaves seven `LoadTile`s with seven draws all loading
/// from TMEM word zero, so a shared image holds only the seventh load's
/// texels and every draw samples the seventh sprite.
pub struct RawTriangleTexture<'a, S: TmemByteSource + ?Sized> {
    /// The `SetTile`/`SetTileSize` pair for the tile index the TRIANGLE's own
    /// wire word 0 names -- not a frozen tile 0.
    pub tile: TexrectTileBinding,
    /// TMEM as this triangle's stream position observes it.
    pub tmem: &'a S,
    pub lut_mode: TextureLutMode,
}

#[cfg(test)]
impl<'a, S: TmemByteSource + ?Sized> RawTriangleTexture<'a, S> {
    fn texels(&self) -> RawTriangleTexels<'a, S> {
        RawTriangleTexels {
            tmem: self.tmem,
            lut_mode: self.lut_mode,
        }
    }
}

/// What a textured raw triangle samples from, apart from its tiles: the TMEM
/// image its stream position observes (selected by the caller, exactly as
/// for [`RawTriangleTexture`]) and its TLUT mode. The tile descriptors come
/// from the [`TriangleTileTable`] passed beside it, so the base tile is
/// resolved only by the path that reads it: up front for a non-LOD draw,
/// per selecting pixel under the LOD stage.
pub(crate) struct RawTriangleTexels<'a, S: TmemByteSource + ?Sized> {
    pub(crate) tmem: &'a S,
    pub(crate) lut_mode: TextureLutMode,
}

#[cfg(test)]
/// The tile table a caller holding only a base-tile binding implies.
fn base_tile_table<S: TmemByteSource + ?Sized>(
    texture: Option<&RawTriangleTexture<'_, S>>,
    triangle: &RawTriangle,
) -> TriangleTileTable {
    texture.map_or_else(TriangleTileTable::default, |texture| {
        TriangleTileTable::default().with(triangle.tile(), texture.tile)
    })
}

/// Rasterizes one flat raw triangle into `resident_bytes`, returning the
/// full-extent result.
///
/// `declared` is the DECODER's own `ResourceAccess` run for this triangle.
/// This executor recomputes the row list from `triangle_span::scissored_rows`
/// -- the same function the decoder called -- and refuses by name unless
/// every declared range is exactly the byte range of the row at the same
/// position.
///
/// Comparing the RANGES, not merely the count, is deliberate. Equal counts
/// would leave the equality an inference ("the two walks differ only in
/// their height bound, and the widths are always the same value, so equal
/// lengths implies equal rows"). Comparing the ranges makes it a check.
///
/// That check is not belt-and-braces; it is the whole safety argument. The
/// decoder bounds its row walk by installed RDRAM and a fixed cap, because
/// `SetColorImage` carries no height and the target extent does not exist at
/// decode time. This executor bounds the same walk by the real extent. The
/// two bounds are different, so the two lists CAN differ -- and if they do,
/// `fill_completed_writes` would slice and digest bytes for every declared
/// row including ones this raster never visited, putting stale content into
/// guest RDRAM under a valid digest. Refusing here is the only place that
/// divergence is visible.
///
/// `resident_bytes` is required and must be the target's full extent: a
/// triangle covers a sub-region, so every pixel outside it must come from
/// real prior content, which in the composed schedule is the previous
/// command's own output.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn execute_raw_triangle<'a, S: TmemByteSource + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    triangle: &RawTriangle,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    resident_bytes: impl Into<Cow<'a, [u8]>>,
    declared: &[fn64_render_ir::ResourceAccess],
    texture: Option<RawTriangleTexture<'_, S>>,
    depth: Option<RawTriangleDepth<'_>>,
) -> Result<CompletedColorTargetWrite, TexrectExecutionError> {
    execute_raw_triangle_selected_with_tiles(
        candidate,
        other_mode,
        triangle,
        None,
        shading,
        blend_registers,
        resident_bytes,
        declared,
        texture.as_ref().map(RawTriangleTexture::texels),
        base_tile_table(texture.as_ref(), triangle),
        depth,
        None,
        FragmentProgramSelection::AdmitExact,
    )
}

/// Depth parameters for a strip-prepared raw triangle (without borrowing the
/// shared depth slice so multiple triangles can be prepared before strip
/// splitting).
#[derive(Clone, Copy)]
pub(crate) struct PreparedTriangleDepthConfig {
    pub(crate) compare: bool,
    pub(crate) update: bool,
    pub(crate) mode: DepthMode,
    pub(crate) source_is_primitive: bool,
    pub(crate) prim_depth: Option<PrimDepth>,
}

/// One raw triangle validated and prepared for horizontal strip-parallel
/// execution across `band_pool`.
pub(crate) struct PreparedRawTriangleStrip<S: TmemByteSource + Sync> {
    format: ColorTargetFormat,
    width: u32,
    triangle: RawTriangle,
    rows: Vec<triangle_span::CoveredRow>,
    rectangle: TargetRectangle,
    y_min: u32,
    y_max: u32,
    declared_pixels: u64,
    shading: TexrectShading,
    base_inputs: crate::CombinerInputs,
    shade: Option<[triangle_span::AttributePlane; 4]>,
    texture_planes: Option<[triangle_span::AttributePlane; 3]>,
    texture_binding: Option<(TexrectTileBinding, TextureLutMode)>,
    tmem: Option<S>,
    lod_raster: Option<LodRaster>,
    perspective: bool,
    blend_state: crate::BlendModeState,
    stages: TexrectFragmentStages,
    evaluation: TexrectCombinerEvaluation,
    fragment_program: RawTriangleFragmentProgram,
    incremental_texture_planes: bool,
    use_span_programs: bool,
    prepared_sampler: Option<PreparedTextureSampler>,
    prepared_sampler1: Option<(PreparedTextureSampler, TmemFirstRowParity)>,
    convert: Option<crate::state::CombinerConstantRegisters>,
    depth_config: Option<PreparedTriangleDepthConfig>,
}

impl<S: TmemByteSource + Sync> PreparedRawTriangleStrip<S> {
    #[inline]
    pub(crate) const fn rectangle(&self) -> TargetRectangle {
        self.rectangle
    }

    #[inline]
    pub(crate) const fn y_bounds(&self) -> (u32, u32) {
        (self.y_min, self.y_max)
    }

    #[inline]
    pub(crate) const fn declared_pixels(&self) -> u64 {
        self.declared_pixels
    }

    #[inline]
    pub(crate) const fn uses_depth(&self) -> bool {
        self.depth_config.is_some()
    }

    #[inline]
    pub(crate) const fn writes_depth(&self) -> bool {
        matches!(self.depth_config, Some(cfg) if cfg.update)
    }

    /// Rasterizes every row of this triangle within `[strip_y0, strip_y1)`
    /// into the strip-local color, coverage, and depth slices.
    pub(crate) fn raster_strip(
        &self,
        strip_bytes: &mut [u8],
        strip_coverage: Option<&mut [u8]>,
        strip_depth: Option<DepthCells<'_>>,
        strip_y0: u32,
        strip_y1: u32,
    ) -> Result<(), TexrectExecutionError> {
        if self.y_max <= strip_y0 || self.y_min >= strip_y1 {
            return Ok(());
        }
        let start = if self.y_min >= strip_y0 {
            0
        } else {
            self.rows.partition_point(|row| row.y < strip_y0)
        };
        let end = if self.y_max <= strip_y1 {
            self.rows.len()
        } else {
            start + self.rows[start..].partition_point(|row| row.y < strip_y1)
        };
        if start >= end {
            return Ok(());
        }
        let texture = self.texture_binding.map(|(tile, lut_mode)| RawTriangleTexture {
            tile,
            tmem: self
                .tmem
                .as_ref()
                .expect("prepared texture binding carries tmem"),
            lut_mode,
        });
        let lod = self.lod_raster.map(|raster| LodInput {
            raster,
            tmem: self.tmem.as_ref().expect("prepared lod carries tmem"),
        });
        let depth = self.depth_config.map(|cfg| {
            let cells = match (cfg.update, strip_depth) {
                (true, Some(DepthCells::ReadWrite(cells))) => DepthCells::ReadWrite(cells),
                (false, Some(DepthCells::ReadWrite(cells))) => DepthCells::ReadOnly(cells),
                (false, Some(DepthCells::ReadOnly(cells))) => DepthCells::ReadOnly(cells),
                (true, Some(DepthCells::ReadOnly(_))) => {
                    unreachable!("segment bound ReadWrite depth whenever any draw updates Z")
                }
                (_, None) => unreachable!("segment depth slice bound for depth draw"),
            };
            RawTriangleDepth {
                cells,
                compare: cfg.compare,
                mode: cfg.mode,
                source_is_primitive: cfg.source_is_primitive,
                prim_depth: cfg.prim_depth,
            }
        });
        raster_triangle_scalar(
            strip_bytes,
            self.format,
            self.width,
            &self.triangle,
            &self.rows[start..end],
            self.shading,
            self.base_inputs,
            self.shade,
            self.texture_planes,
            texture,
            self.perspective,
            self.blend_state,
            self.stages,
            self.evaluation,
            self.fragment_program,
            self.incremental_texture_planes,
            self.use_span_programs,
            self.prepared_sampler,
            self.prepared_sampler1,
            self.convert,
            lod,
            strip_coverage,
            depth,
            strip_y0,
        )
    }
}

/// Validates and prepares one raw triangle for strip-parallel execution
/// without mutating the target buffers. Runs the exact same admission,
/// journal-range verification, and sampler preparation as
/// [`execute_raw_triangle_with_tile_table`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_raw_triangle_strip<S: TmemByteSource + Sync>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    triangle: RawTriangle,
    scissor: Option<crate::targets::RdpScissorRect>,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    declared: &[fn64_render_ir::ResourceAccess],
    texels: Option<(S, TextureLutMode)>,
    tiles: TriangleTileTable,
    depth_config: Option<PreparedTriangleDepthConfig>,
) -> Result<PreparedRawTriangleStrip<S>, TexrectExecutionError> {
    let evaluation = admitted_cycle_evaluation(other_mode.cycle_type())?;
    if matches!(evaluation, TexrectCombinerEvaluation::BlitsTheTexel) {
        return Err(TexrectExecutionError::UnsupportedCycleType {
            cycle_type: CycleType::Copy,
        });
    }
    let cycles = evaluation
        .validated_cycles()
        .expect("Copy cycle was refused above, and Fill by admitted_cycle_evaluation");
    let textured = triangle.flags().textured();
    if !textured && texels.is_some() {
        return Err(
            TexrectExecutionError::TriangleTextureBindingDisagreesWithOpcode {
                opcode_textured: textured,
                binding_present: true,
            },
        );
    }
    let texel_available = textured && texels.is_some();
    let lod_stage = if texel_available || (!textured && shading.reads_lod_fraction(cycles)) {
        LodStage::try_admit(other_mode, &triangle, shading, cycles)?
    } else {
        None
    };
    let validated = shading
        .validate_combiner_program_for_tiles(
            CombinerPrimitive::Triangle,
            cycles,
            texel_available,
            texel_available,
            if lod_stage.is_some() {
                LodFractionSource::PerPixelLodStage
            } else {
                LodFractionSource::Unavailable
            },
        )
        .map_err(|err| {
            let reads_texture_source = shading.tile_usage(cycles).needs_any()
                || triangle_runs_lod_stage(other_mode, &triangle, shading);
            if textured && !texel_available && reads_texture_source {
                TexrectExecutionError::TriangleTextureBindingDisagreesWithOpcode {
                    opcode_textured: true,
                    binding_present: false,
                }
            } else {
                err
            }
        })?;
    let mut base_inputs = validated.base_inputs();
    let validated = validated.with_noise_target_generation(candidate.generation().get());
    let tile_usage = validated.tile_usage(cycles);
    let sampling = TriangleSampling::resolve(other_mode, tile_usage, validated)?;
    let (texture_binding, tmem, active_tile1, lod_raster) = match (lod_stage, texels) {
        (Some(stage), Some((tmem, lut_mode))) => (
            None,
            Some(tmem),
            None,
            Some(LodRaster::prepare(
                stage,
                tile_usage,
                &tiles,
                lut_mode,
                sampling.filter,
                first_row_parity,
            )),
        ),
        (Some(stage), None) => {
            base_inputs.lod_fraction = stage.select_untextured().fraction.combiner_input();
            (None, None, None, None)
        }
        (None, Some((tmem, lut_mode))) if tile_usage.needs_any() => {
            let tile =
                TexrectTileBinding::or_power_on(tiles.get(triangle.tile()), "rdp.tile_unset");
            let tile1 = if tile_usage.needs_tile1() {
                Some(TexrectTileBinding::or_power_on(
                    tiles.get(triangle.tile().wrapping_add(1)),
                    "rdp.tile_unset",
                ))
            } else {
                None
            };
            (Some((tile, lut_mode)), Some(tmem), tile1, None)
        }
        (None, _) => (None, None, None, None),
    };
    let blend_state = blend_registers.mode_state(other_mode);
    let shade_alpha_source = if triangle.flags().shaded() {
        BlendShadeAlphaSource::InterpolatedVertexShade
    } else {
        BlendShadeAlphaSource::Unavailable
    };
    require_blendable_mode_for(
        blend_state,
        shade_alpha_source,
    )?;
    let stages = TexrectFragmentStages::try_new_with_dither(
        other_mode,
        blend_registers.blend_color(),
        Some(DitherSample::new(validated.draw_noise(), 0, 0)),
    )?;

    let key = candidate.key();
    let format = key.format();
    let extent = key.extent();
    let rows = triangle_span::resident_rows(&triangle, key, scissor);
    if rows.len() != declared.len() {
        return Err(
            TexrectExecutionError::TriangleRowCountDisagreesWithJournal {
                declared: declared.len(),
                rasterized: rows.len(),
            },
        );
    }
    let base = key.address().get();
    let bpp = format.bytes_per_pixel();
    for (position, (row, access)) in rows.iter().zip(declared.iter()).enumerate() {
        let start = base + (row.y * extent.width() + row.x0) * bpp;
        let len = (row.x1 - row.x0) * bpp;
        let fn64_render_ir::ResourceRegion::Rdram { range, .. } = access.region() else {
            return Err(
                TexrectExecutionError::TriangleRowRangeDisagreesWithJournal {
                    position,
                    declared: (0, 0),
                    rasterized: (start, len),
                },
            );
        };
        let declared_range = (range.start().get(), range.len());
        if declared_range != (start, len) {
            return Err(
                TexrectExecutionError::TriangleRowRangeDisagreesWithJournal {
                    position,
                    declared: declared_range,
                    rasterized: (start, len),
                },
            );
        }
    }
    if rows.is_empty() {
        return Err(TexrectExecutionError::Target(TargetError::ZeroRectangle {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }));
    }
    let y_min = rows[0].y;
    let last = rows.last().expect("rows is non-empty");
    let y_max = last.y + 1;
    let mut min_x = u32::MAX;
    let mut max_x = 0u32;
    let mut declared_pixels = 0u64;
    for row in &rows {
        min_x = min_x.min(row.x0);
        max_x = max_x.max(row.x1);
        declared_pixels += u64::from(row.x1 - row.x0);
    }
    let rectangle = TargetRectangle::try_new(min_x, y_min, max_x - min_x, y_max - y_min)?;
    if rectangle.x() + rectangle.width() > extent.width()
        || rectangle.y() + rectangle.height() > extent.height()
    {
        return Err(TexrectExecutionError::OutsideTarget { key, rectangle });
    }
    let shade = triangle.shade().map(triangle_span::shade_planes);
    let texture_planes = (texel_available && (tile_usage.needs_any() || lod_raster.is_some()))
        .then(|| triangle.texture().map(triangle_span::texture_planes))
        .flatten();
    let fragment_program =
        if active_tile1.is_some() || lod_raster.is_some() || blend_state_reads_shade_alpha(blend_state) {
            RawTriangleFragmentProgram::GenericTerminal(TriangleCombiner::Generic)
        } else {
            select_fragment_program(
                format,
                &triangle,
                validated,
                blend_state,
                evaluation,
                FragmentProgramSelection::AdmitExact,
            )
        };
    let texture_filter = sampling.filter;
    let prepared_sampler = if tile_usage.needs_tile0() && lod_raster.is_none() {
        texture_binding
            .map(|(tile, lut_mode)| {
                PreparedTextureSampler::try_new(
                    tile.descriptor(),
                    tile.size(),
                    lut_mode,
                    texture_filter,
                )
            })
            .transpose()
            .map_err(|source| TexrectExecutionError::Sample {
                column: rows[0].x0,
                row: rows[0].y,
                source,
            })?
    } else {
        None
    };
    let prepared_sampler1 = match (active_tile1, texture_binding) {
        (Some(tile1), Some((_, lut_mode))) => {
            let sampler1 = PreparedTextureSampler::try_new(
                tile1.descriptor(),
                tile1.size(),
                lut_mode,
                texture_filter,
            )
            .map_err(|source| TexrectExecutionError::Sample {
                column: rows[0].x0,
                row: rows[0].y,
                source,
            })?;
            Some((sampler1, first_row_parity(tile1)))
        }
        (None, _) => None,
        (Some(_), None) => {
            unreachable!("active_tile1 is admitted only with a primary texture binding")
        }
    };
    let exact_stepping = force_exact_stepping();
    let incremental_texture_planes = incremental_texture_planes_enabled() && !exact_stepping;
    let use_span_programs = span_programs::enabled();

    Ok(PreparedRawTriangleStrip {
        format,
        width: extent.width(),
        triangle,
        rows,
        rectangle,
        y_min,
        y_max,
        declared_pixels,
        shading: validated,
        base_inputs,
        shade,
        texture_planes,
        texture_binding,
        tmem,
        lod_raster,
        perspective: other_mode.texture_perspective(),
        blend_state,
        stages,
        evaluation,
        fragment_program,
        incremental_texture_planes,
        use_span_programs,
        prepared_sampler,
        prepared_sampler1,
        convert: sampling.convert,
        depth_config,
    })
}

pub(crate) fn draw_census_enabled() -> bool {
    draw_census::enabled()
}

/// [`execute_raw_triangle`] with every tile descriptor current at the
/// triangle's stream position, which `TEXEL1` and the per-pixel LOD stage
/// select from, and the optional exact coverage sidecar.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_raw_triangle_with_tile_table<'a, S: TmemByteSource + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    triangle: &RawTriangle,
    scissor: Option<crate::targets::RdpScissorRect>,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    resident_bytes: impl Into<Cow<'a, [u8]>>,
    declared: &[fn64_render_ir::ResourceAccess],
    texels: Option<RawTriangleTexels<'_, S>>,
    tiles: TriangleTileTable,
    depth: Option<RawTriangleDepth<'_>>,
    coverage: Option<ColorCoverageState>,
) -> Result<CompletedColorTargetWrite, TexrectExecutionError> {
    execute_raw_triangle_selected_with_tiles(
        candidate,
        other_mode,
        triangle,
        scissor,
        shading,
        blend_registers,
        resident_bytes,
        declared,
        texels,
        tiles,
        depth,
        coverage,
        FragmentProgramSelection::AdmitExact,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_raw_triangle_with_coverage<'a, S: TmemByteSource + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    triangle: &RawTriangle,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    resident_bytes: impl Into<Cow<'a, [u8]>>,
    declared: &[fn64_render_ir::ResourceAccess],
    texture: Option<RawTriangleTexture<'_, S>>,
    depth: Option<RawTriangleDepth<'_>>,
    coverage: ColorCoverageState,
) -> Result<CompletedColorTargetWrite, TexrectExecutionError> {
    execute_raw_triangle_selected_with_tiles(
        candidate,
        other_mode,
        triangle,
        None,
        shading,
        blend_registers,
        resident_bytes,
        declared,
        texture.as_ref().map(RawTriangleTexture::texels),
        base_tile_table(texture.as_ref(), triangle),
        depth,
        Some(coverage),
        FragmentProgramSelection::AdmitExact,
    )
}

#[derive(Clone, Copy)]
enum FragmentProgramSelection {
    AdmitExact,
    #[cfg(test)]
    GenericOracle,
    #[cfg(test)]
    FogNoiseGenericTerminalOracle,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn execute_raw_triangle_selected<'a, S: TmemByteSource + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    triangle: &RawTriangle,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    resident_bytes: impl Into<Cow<'a, [u8]>>,
    declared: &[fn64_render_ir::ResourceAccess],
    texture: Option<RawTriangleTexture<'_, S>>,
    depth: Option<RawTriangleDepth<'_>>,
    coverage: Option<ColorCoverageState>,
    fragment_selection: FragmentProgramSelection,
) -> Result<CompletedColorTargetWrite, TexrectExecutionError> {
    execute_raw_triangle_selected_with_tiles(
        candidate,
        other_mode,
        triangle,
        None,
        shading,
        blend_registers,
        resident_bytes,
        declared,
        texture.as_ref().map(RawTriangleTexture::texels),
        base_tile_table(texture.as_ref(), triangle),
        depth,
        coverage,
        fragment_selection,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_raw_triangle_selected_with_tiles<'a, S: TmemByteSource + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    triangle: &RawTriangle,
    scissor: Option<crate::targets::RdpScissorRect>,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    resident_bytes: impl Into<Cow<'a, [u8]>>,
    declared: &[fn64_render_ir::ResourceAccess],
    texels: Option<RawTriangleTexels<'_, S>>,
    tiles: TriangleTileTable,
    depth: Option<RawTriangleDepth<'_>>,
    coverage: Option<ColorCoverageState>,
    fragment_selection: FragmentProgramSelection,
) -> Result<CompletedColorTargetWrite, TexrectExecutionError> {
    let mut bytes = resident_bytes.into().into_owned();
    // Cycle, combiner-program, blender and fragment-stage admission all run
    // BEFORE any pixel is produced, so a mode this executor cannot evaluate
    // exactly refuses with an untouched target rather than a half-drawn one.
    // Same order and same reason as `execute_texture_rectangle`.
    let evaluation = admitted_cycle_evaluation(other_mode.cycle_type())?;
    // Copy cycle blits a texel. An untextured triangle has no texel to blit,
    // so unlike a texrect this executor cannot pass it through -- refused by
    // the same named error the cycle admission uses, rather than combining
    // against a fabricated zero texel.
    if matches!(evaluation, TexrectCombinerEvaluation::BlitsTheTexel) {
        return Err(TexrectExecutionError::UnsupportedCycleType {
            cycle_type: CycleType::Copy,
        });
    }
    let cycles = evaluation
        .validated_cycles()
        .expect("Copy cycle was refused above, and Fill by admitted_cycle_evaluation");
    // A shaded triangle reads `Shade` from its coefficient planes; an
    // unshaded one reads `base_inputs`' zero, the same rule as a texture
    // rectangle (see `TexrectShading::base_inputs`).
    // **`texel_available` is the wire opcode's own texture bit AND a
    // resolved binding**, never one without the other. A textured triangle
    // whose caller passed no `RawTriangleTexture` would combine against a
    // fabricated zero texel; a caller that passed one for an UNtextured
    // triangle has no S/T/W planes to evaluate. Both are refused by this
    // one equality rather than tolerated in either direction.
    let textured = triangle.flags().textured();
    if !textured && texels.is_some() {
        return Err(
            TexrectExecutionError::TriangleTextureBindingDisagreesWithOpcode {
                opcode_textured: textured,
                binding_present: texels.is_some(),
            },
        );
    }
    let texel_available = textured && texels.is_some();
    // paraLLEl-RDP runs `compute_lod_2cycle` when `tex_lod_en` is set or a
    // two-cycle combiner reads LOD_FRACTION, whether or not a texel is
    // sampled; see `lod`'s module doc. An untextured triangle has zero S/T/W
    // planes and evaluates a triangle-constant `LOD_FRACTION` via
    // `LodStage::select_untextured`.
    let lod_stage = if texel_available || (!textured && shading.reads_lod_fraction(cycles)) {
        LodStage::try_admit(other_mode, triangle, shading, cycles)?
    } else {
        None
    };
    let validated = shading
        .validate_combiner_program_for_tiles(
            CombinerPrimitive::Triangle,
            cycles,
            texel_available,
            texel_available,
            if lod_stage.is_some() {
                LodFractionSource::PerPixelLodStage
            } else {
                LodFractionSource::Unavailable
            },
        )
        .map_err(|err| {
            // Only a program that would have read the texture source is a
            // binding disagreement; any other refusal keeps its own name.
            let reads_texture_source = shading.tile_usage(cycles).needs_any()
                || triangle_runs_lod_stage(other_mode, triangle, shading);
            if textured && !texel_available && reads_texture_source {
                TexrectExecutionError::TriangleTextureBindingDisagreesWithOpcode {
                    opcode_textured: true,
                    binding_present: false,
                }
            } else {
                err
            }
        })?;
    let mut base_inputs = validated.base_inputs();
    let validated = validated.with_noise_target_generation(candidate.generation().get());
    let tile_usage = validated.tile_usage(cycles);
    let sampling = TriangleSampling::resolve(other_mode, tile_usage, validated)?;
    // Under the LOD stage every tile, the base included, is resolved per
    // pixel from `tiles`, so only a selected unbound tile is refused. A
    // non-LOD draw samples the base tile (and `TEXEL1`'s fixed
    // `(tile + 1) & 7`) at every pixel, so it resolves them here.
    let (active_texture, active_tile1, lod) = match (lod_stage, texels) {
        (Some(stage), Some(texels)) => (
            None,
            None,
            Some(LodInput {
                raster: LodRaster::prepare(
                    stage,
                    tile_usage,
                    &tiles,
                    texels.lut_mode,
                    sampling.filter,
                    first_row_parity,
                ),
                tmem: texels.tmem,
            }),
        ),
        (Some(stage), None) => {
            // Untextured triangle reading `LOD_FRACTION`: zero S/T/W
            // derivatives make `compute_lod` constant across the triangle.
            base_inputs.lod_fraction = stage.select_untextured().fraction.combiner_input();
            (None, None, None)
        }
        (None, Some(texels)) if tile_usage.needs_any() => {
            let tile = TexrectTileBinding::or_power_on(tiles.get(triangle.tile()), "rdp.tile_unset");
            let tile1 = if tile_usage.needs_tile1() {
                Some(TexrectTileBinding::or_power_on(
                    tiles.get(triangle.tile().wrapping_add(1)),
                    "rdp.tile_unset",
                ))
            } else {
                None
            };
            let texture = RawTriangleTexture {
                tile,
                tmem: texels.tmem,
                lut_mode: texels.lut_mode,
            };
            (Some(texture), tile1, None)
        }
        (None, _) => (None, None, None),
    };
    let blend_state = blend_registers.mode_state(other_mode);
    let shade_alpha_source = if triangle.flags().shaded() {
        BlendShadeAlphaSource::InterpolatedVertexShade
    } else {
        BlendShadeAlphaSource::Unavailable
    };
    require_blendable_mode_for(
        blend_state,
        shade_alpha_source,
    )?;
    let stages = TexrectFragmentStages::try_new_with_dither(
        other_mode,
        blend_registers.blend_color(),
        Some(DitherSample::new(validated.draw_noise(), 0, 0)),
    )?;

    let key = candidate.key();
    let format = key.format();
    let extent = key.extent();
    let bytes_per_pixel = format.bytes_per_pixel() as usize;
    let full_len = (extent.pixels() as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or(TargetError::PixelBufferLengthOverflow {
            pixels: extent.pixels() as usize,
            bytes_per_pixel: format.bytes_per_pixel(),
        })?;
    if bytes.len() != full_len {
        return Err(TargetError::CompletedByteLengthMismatch {
            key,
            generation: candidate.generation(),
            expected: full_len,
            actual: bytes.len(),
        }
        .into());
    }
    let mut coverage = ColorCoverageState::for_draw(coverage, key, &bytes);

    // **The rows the DECODER declared, recomputed here from the same
    // function with the same inputs.** Not a second derivation: identical
    // call, identical arguments, so it cannot disagree. The alternative --
    // threading the decoder's `Vec` through the executor signature -- was
    // rejected because the executor also needs the target extent to bound
    // the walk, and the decoder has no extent to bound it with. Instead the
    // extent is checked against the rows below, and a row outside it is a
    // named refusal rather than a silent clip.
    let rows = triangle_span::resident_rows(triangle, key, scissor);
    if rows.len() != declared.len() {
        return Err(
            TexrectExecutionError::TriangleRowCountDisagreesWithJournal {
                declared: declared.len(),
                rasterized: rows.len(),
            },
        );
    }
    // Range for range, in order. Each row's bytes start at the target's own
    // base plus `(y * width + x0) * bpp` and run `(x1 - x0) * bpp` -- which
    // is the identical arithmetic `plan_raw_triangle` used, over the
    // identical row, so a mismatch means the two walks genuinely disagreed.
    let base = key.address().get();
    let bpp = format.bytes_per_pixel();
    for (position, (row, access)) in rows.iter().zip(declared.iter()).enumerate() {
        let start = base + (row.y * extent.width() + row.x0) * bpp;
        let len = (row.x1 - row.x0) * bpp;
        // A non-RDRAM region is refused outright rather than mapped to a
        // sentinel: `(0, 0)` would be indistinguishable from a legitimate
        // zero-length range at address zero, and "this access names the
        // wrong RESOURCE" is a different fault from "it names the wrong
        // bytes". `verify_accesses_inside` already proved the resource
        // upstream, which is exactly why this arm must not quietly agree.
        let fn64_render_ir::ResourceRegion::Rdram { range, .. } = access.region() else {
            return Err(
                TexrectExecutionError::TriangleRowRangeDisagreesWithJournal {
                    position,
                    declared: (0, 0),
                    rasterized: (start, len),
                },
            );
        };
        let declared_range = (range.start().get(), range.len());
        if declared_range != (start, len) {
            return Err(
                TexrectExecutionError::TriangleRowRangeDisagreesWithJournal {
                    position,
                    declared: declared_range,
                    rasterized: (start, len),
                },
            );
        }
    }
    if rows.is_empty() {
        // A triangle whose declared rows are all empty at this extent has
        // nothing to draw. The caller only reaches this executor for a
        // triangle the decoder DID declare rows for, so an empty list here
        // means the executor's extent and the decoder's RDRAM bound
        // disagree -- a named refusal, never a silent no-op that would
        // leave declared ranges holding stale bytes.
        return Err(TexrectExecutionError::Target(TargetError::ZeroRectangle {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }));
    }
    // The journal describes resident color bytes. An independently backed
    // Z image can still receive fragments in the padded tail of the row.
    let rows = if key.has_partial_row() && other_mode.depth_update_enabled() {
        triangle_span::scissored_rows(triangle, extent.width(), extent.height(), scissor)
    } else {
        rows
    };
    let last = rows.last().expect("rows is non-empty");
    let rectangle = TargetRectangle::try_new(
        rows.iter().map(|row| row.x0).min().expect("non-empty"),
        rows[0].y,
        {
            let left = rows.iter().map(|row| row.x0).min().expect("non-empty");
            let right = rows.iter().map(|row| row.x1).max().expect("non-empty");
            right - left
        },
        last.y - rows[0].y + 1,
    )?;
    if rectangle.x() + rectangle.width() > extent.width()
        || rectangle.y() + rectangle.height() > extent.height()
    {
        return Err(TexrectExecutionError::OutsideTarget { key, rectangle });
    }

    // The four RGBA shade planes, decoded from this triangle's own shade
    // coefficient block. `None` for an unshaded triangle, which is a fact
    // about the wire opcode rather than a missing value.
    let shade = triangle.shade().map(triangle_span::shade_planes);

    // The three S/T/W planes, decoded from this triangle's OWN texture
    // coefficient block by the same `coefficient_components` the shade
    // block goes through -- not a second transcription of the split
    // fixed-point layout. `None` exactly when the wire opcode has no
    // texture bit, which the equality above already proved matches
    // `texture`.
    let texture_planes = (texel_available && (tile_usage.needs_any() || lod.is_some()))
        .then(|| triangle.texture().map(triangle_span::texture_planes))
        .flatten();

    let draw_census_start = draw_census::enabled().then(std::time::Instant::now);
    let draw_census_key = draw_census_start.map(|_| draw_census::Key {
        combine_low: shading.combine().low(),
        combine_high: shading.combine().high(),
        other_mode_high: other_mode.high(),
        other_mode_low: other_mode.low(),
        evaluation: match evaluation {
            TexrectCombinerEvaluation::OneCycle => 1,
            TexrectCombinerEvaluation::TwoCycle => 2,
            TexrectCombinerEvaluation::BlitsTheTexel => 0,
        },
        format: match format {
            ColorTargetFormat::Index8 => 8,
            ColorTargetFormat::Rgba16 => 16,
            ColorTargetFormat::Rgba32 => 32,
        },
        textured: active_texture.is_some() || lod.is_some(),
        perspective: other_mode.texture_perspective(),
        depth: depth.is_some(),
    });
    let rasterized = raster_triangle(
        &mut bytes,
        format,
        extent.width(),
        triangle,
        &rows,
        validated,
        base_inputs,
        shade,
        texture_planes,
        active_texture,
        tile_usage,
        sampling,
        active_tile1,
        lod,
        other_mode.texture_perspective(),
        blend_state,
        stages,
        evaluation,
        depth,
        Some(coverage.cells_mut()),
        fragment_selection,
    );
    rasterized?;
    if let (Some(start), Some(census_key)) = (draw_census_start, draw_census_key) {
        draw_census::note(
            census_key,
            rows.iter().map(|row| u64::from(row.x1 - row.x0)).sum(),
            start.elapsed(),
        );
    }

    let device_bytes = DeviceColorBytes::new_for_fill(key, candidate.generation(), format, bytes)?;
    Ok(CompletedColorTargetWrite::new_for_fill(
        key,
        candidate.generation(),
        key.range(),
        rectangle,
        device_bytes,
        Some(coverage),
    ))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn execute_raw_triangle_generic_oracle<'a, S: TmemByteSource + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    triangle: &RawTriangle,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    resident_bytes: impl Into<Cow<'a, [u8]>>,
    declared: &[fn64_render_ir::ResourceAccess],
    texture: Option<RawTriangleTexture<'_, S>>,
    depth: Option<RawTriangleDepth<'_>>,
) -> Result<CompletedColorTargetWrite, TexrectExecutionError> {
    execute_raw_triangle_selected(
        candidate,
        other_mode,
        triangle,
        shading,
        blend_registers,
        resident_bytes,
        declared,
        texture,
        depth,
        None,
        FragmentProgramSelection::GenericOracle,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn execute_raw_triangle_with_coverage_generic_oracle<'a, S: TmemByteSource + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    triangle: &RawTriangle,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    resident_bytes: impl Into<Cow<'a, [u8]>>,
    declared: &[fn64_render_ir::ResourceAccess],
    texture: Option<RawTriangleTexture<'_, S>>,
    coverage: ColorCoverageState,
) -> Result<CompletedColorTargetWrite, TexrectExecutionError> {
    execute_raw_triangle_selected(
        candidate,
        other_mode,
        triangle,
        shading,
        blend_registers,
        resident_bytes,
        declared,
        texture,
        None,
        Some(coverage),
        FragmentProgramSelection::GenericOracle,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn execute_raw_triangle_fog_noise_generic_terminal_oracle<'a, S: TmemByteSource + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    triangle: &RawTriangle,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    resident_bytes: impl Into<Cow<'a, [u8]>>,
    declared: &[fn64_render_ir::ResourceAccess],
    texture: Option<RawTriangleTexture<'_, S>>,
    depth: Option<RawTriangleDepth<'_>>,
) -> Result<CompletedColorTargetWrite, TexrectExecutionError> {
    execute_raw_triangle_selected(
        candidate,
        other_mode,
        triangle,
        shading,
        blend_registers,
        resident_bytes,
        declared,
        texture,
        depth,
        None,
        FragmentProgramSelection::FogNoiseGenericTerminalOracle,
    )
}

/// The per-pixel loop, over exactly the declared rows.
///
/// **Every pixel in a declared run is visited**, including the ones whose
/// subpixel coverage is zero. A zero-coverage pixel is not skipped and not
/// left untouched: it is written back with the byte it already held. That is
/// what makes a declared byte range's digest describe real, current content
/// even though the range is a superset of the covered pixels -- and it costs
/// nothing, because the source of that byte is the resident copy this
/// function is mutating in place.
///
/// The colour of a covered pixel comes from the latched combiner program
/// evaluated through [`combine_one_texel`], the texrect path's own
/// evaluator.
///
/// `Texel0` is passed as zero and it is never read: this executor admits
/// only UNTEXTURED triangles, so there is no texel, and a program selecting
/// `Texel0` would be combining against a value nothing produced. That is
/// the one selector the admission cannot currently refuse, because
/// `ADMITTED_COLOR_INPUTS` admits it for the texrect path that shares the
/// table -- see this module's `Nonclaim` below.
///
/// A SHADED triangle's `Shade` comes from real per-pixel interpolation of
/// its own coefficient planes; an unshaded one's is zero.
fn prepared_combiner_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_PREPARED_TRIANGLE_COMBINER") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => {
                panic!("FN64_PREPARED_TRIANGLE_COMBINER must be exactly 0 or 1, got {value:?}")
            }
            None => true,
        },
    )
}

fn exact_fragment_programs_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_EXACT_FRAGMENT_PROGRAMS") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => {
                panic!("FN64_EXACT_FRAGMENT_PROGRAMS must be exactly 0 or 1, got {value:?}")
            }
            None => true,
        },
    )
}

/// Which of the rasterizer's two attribute-walk paths a draw takes.
///
/// **Test-only, and a differential harness rather than a knob.** The
/// scanline loop below carries two evaluations of the same plane: inside a
/// run it advances the previous pixel's value by the masked X slope
/// (`AttributeSpanRow::step`), and on a run break it re-evaluates the exact
/// span formula (`AttributeSpanRow::interpolate`). Production always takes
/// the first where it can; `Exact` forces the second at every covered pixel
/// so a property test can assert the two agree over a generated triangle
/// domain.
///
/// This loop is the CPU oracle the live GPU compute path was certified
/// byte-identical against (`docs/plans/WM2000-COMPUTE-RASTER.md`), so a
/// divergence between its two paths is a divergence in the oracle itself.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stepping {
    /// Step within a run, re-evaluate on a break. Production behaviour.
    Incremental,
    /// Re-evaluate the exact formula at every covered pixel.
    Exact,
}

#[cfg(test)]
thread_local! {
    /// Forces `Stepping::Exact` for the current thread's draws.
    ///
    /// A thread-local rather than a new argument because the exact arm has
    /// to reach BOTH attribute families. Texture already had a runtime
    /// selector (`incremental_texture_planes`); shade did not -- production
    /// shade always steps -- and adding a production argument to reach it is
    /// exactly the signature change this task forbids. Thread-local rather
    /// than a `static` so the rayon row-parallel path above cannot let one
    /// arm's setting leak into the other's.
    static FORCE_EXACT_STEPPING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `body` under the requested attribute-walk path, restoring the
/// previous setting afterwards.
#[cfg(test)]
pub(crate) fn with_stepping<R>(stepping: Stepping, body: impl FnOnce() -> R) -> R {
    let exact = stepping == Stepping::Exact;
    let previous = FORCE_EXACT_STEPPING.with(|cell| cell.replace(exact));
    let result = body();
    FORCE_EXACT_STEPPING.with(|cell| cell.set(previous));
    result
}

#[cfg(test)]
thread_local! {
    /// Draws this thread sent to the band pool, so a band test can prove it
    /// left the inline lane.
    static BANDED_DRAWS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Draws the calling thread has dispatched to the band pool.
#[cfg(test)]
pub(crate) fn banded_draws() -> u64 {
    BANDED_DRAWS.with(std::cell::Cell::get)
}

/// True when this thread is running the `Stepping::Exact` arm.
///
/// Always `false` outside tests, where the compiler folds it away.
#[inline]
pub(crate) fn force_exact_stepping() -> bool {
    #[cfg(test)]
    {
        FORCE_EXACT_STEPPING.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

fn incremental_texture_planes_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_INCREMENTAL_TEXTURE_PLANES") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => {
                panic!("FN64_INCREMENTAL_TEXTURE_PLANES must be exactly 0 or 1, got {value:?}")
            }
            None => true,
        },
    )
}

pub(crate) const MIN_PARALLEL_RASTER_PIXELS: u64 = 8_192;

pub(crate) fn parallel_raster_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = match crate::diag_env::diag_env("FN64_PARALLEL_RASTER") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => panic!(
                "FN64_PARALLEL_RASTER must be exactly 0 or 1, got {value:?}"
            ),
            None => true,
        };
        eprintln!(
            "[fn64-render-wgpu] FN64_PARALLEL_RASTER={} (scanline threshold {} covered-range pixels)",
            u8::from(enabled),
            MIN_PARALLEL_RASTER_PIXELS,
        );
        enabled
    })
}

/// The reference's Texture::sample_rdp applies the selected conversion
/// to both sampled inputs, before the second combiner cycle swaps them.
#[derive(Clone, Copy)]
struct TriangleSampling {
    filter: crate::state::TextureFilter,
    convert: Option<crate::state::CombinerConstantRegisters>,
}

impl TriangleSampling {
    fn resolve(
        mode: OtherMode,
        usage: CombinerTileUsage,
        shading: TexrectShading,
    ) -> Result<Self, TexrectExecutionError> {
        let filter = mode.texture_filter();
        if !usage.needs_tile1() || mode.texture_convert() == 6 {
            return Ok(Self {
                filter,
                convert: None,
            });
        }
        let filter = match mode.texture_convert() {
            0 => crate::state::TextureFilter::Point,
            5 => filter,
            mode => return Err(TexrectExecutionError::ReservedTextureConvert { mode }),
        };
        let registers = shading.constants().unwrap_or_default();
        if !registers.convert_written() {
            fn64_diag::hit(fn64_diag::Kind::NeverWritten, "rdp.convert_unset");
        }
        Ok(Self {
            filter,
            convert: Some(registers),
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn raster_triangle<S: TmemByteSource + ?Sized>(
    bytes: &mut [u8],
    format: ColorTargetFormat,
    width: u32,
    triangle: &RawTriangle,
    rows: &[triangle_span::CoveredRow],
    shading: TexrectShading,
    base_inputs: crate::CombinerInputs,
    shade: Option<[triangle_span::AttributePlane; 4]>,
    texture_planes: Option<[triangle_span::AttributePlane; 3]>,
    texture: Option<RawTriangleTexture<'_, S>>,
    tile_usage: CombinerTileUsage,
    sampling: TriangleSampling,
    tile1: Option<TexrectTileBinding>,
    lod: Option<LodInput<'_, S>>,
    perspective: bool,
    blend_state: crate::BlendModeState,
    stages: TexrectFragmentStages,
    evaluation: TexrectCombinerEvaluation,
    depth: Option<RawTriangleDepth<'_>>,
    mut exact_coverage: Option<&mut [u8]>,
    fragment_selection: FragmentProgramSelection,
) -> Result<(), TexrectExecutionError> {
    const MIN_PARALLEL_PIXELS: u64 = MIN_PARALLEL_RASTER_PIXELS;
    const MIN_PARALLEL_ROWS: usize = 16;

    let parallel_enabled = parallel_raster_enabled;

    let fragment_program =
        if tile1.is_some() || lod.is_some() || blend_state_reads_shade_alpha(blend_state) {
            RawTriangleFragmentProgram::GenericTerminal(TriangleCombiner::Generic)
        } else {
            select_fragment_program(
                format,
                triangle,
                shading,
                blend_state,
                evaluation,
                fragment_selection,
            )
        };
    let texture_filter = sampling.filter;
    let prepared_sampler = if tile_usage.needs_tile0() && lod.is_none() {
        texture
            .as_ref()
            .map(|binding| {
                PreparedTextureSampler::try_new(
                    binding.tile.descriptor(),
                    binding.tile.size(),
                    binding.lut_mode,
                    texture_filter,
                )
            })
            .transpose()
            .map_err(|source| TexrectExecutionError::Sample {
                column: rows[0].x0,
                row: rows[0].y,
                source,
            })?
    } else {
        None
    };
    let prepared_sampler1 = match (tile1, texture.as_ref()) {
        (Some(tile1), Some(binding)) => {
            let sampler1 = PreparedTextureSampler::try_new(
                tile1.descriptor(),
                tile1.size(),
                binding.lut_mode,
                texture_filter,
            )
            .map_err(|source| TexrectExecutionError::Sample {
                column: rows[0].x0,
                row: rows[0].y,
                source,
            })?;
            Some((sampler1, first_row_parity(tile1)))
        }
        (None, _) => None,
        (Some(_), None) => {
            unreachable!("active_tile1 is admitted only with a primary texture binding")
        }
    };
    // Read the exact-stepping override ONCE, on the calling thread. The
    // rayon path below runs rows on worker threads that do not inherit this
    // thread's local, so reading it inside `raster_triangle_scalar` would
    // silently give the parallel arm production stepping. Resolving it here
    // and carrying it as a value makes both arms honour it.
    let exact_stepping = force_exact_stepping();
    let incremental_texture_planes = incremental_texture_planes_enabled() && !exact_stepping;
    let use_span_programs = span_programs::enabled();

    let declared_pixels: u64 = rows.iter().map(|row| u64::from(row.x1 - row.x0)).sum();
    let contiguous_rows = rows
        .windows(2)
        .all(|pair| pair[0].y.checked_add(1) == Some(pair[1].y));
    let census_pixels = crate::combiner::census::enabled();
    let mut band_error = None;
    if depth.is_none()
        && !census_pixels
        && contiguous_rows
        && rows.len() >= MIN_PARALLEL_ROWS
        && declared_pixels >= MIN_PARALLEL_PIXELS
        && parallel_enabled()
        // The exact arm's shade override is a thread-local that rayon
        // workers do not inherit, so the differential runs single-threaded.
        // Bands own disjoint whole rows and preserve the scalar pixel order
        // within each row.
        && !exact_stepping
    {
        let row_stride = width as usize * format.bytes_per_pixel() as usize;

        // The contiguity check above gives each band disjoint, matching rows
        // in the color and coverage buffers. Rows within a band share a sampler.
        const ROWS_PER_BAND: usize = 8;
        let first_y = rows[0].y as usize;
        let end_y = first_y + rows.len();
        let color = &mut bytes[first_y * row_stride..end_y * row_stride];
        let shade_band =
            |color: &mut [u8], coverage: Option<&mut [u8]>, band: &[triangle_span::CoveredRow]| {
                let texture = texture.as_ref().map(|binding| RawTriangleTexture {
                    tile: binding.tile,
                    tmem: binding.tmem,
                    lut_mode: binding.lut_mode,
                });
                raster_triangle_scalar(
                    color,
                    format,
                    width,
                    triangle,
                    band,
                    shading,
                    base_inputs,
                    shade,
                    texture_planes,
                    texture,
                    perspective,
                    blend_state,
                    stages,
                    evaluation,
                    fragment_program,
                    incremental_texture_planes,
                    use_span_programs,
                    prepared_sampler,
                    prepared_sampler1,
                    sampling.convert,
                    lod,
                    coverage,
                    None,
                    band[0].y,
                )
            };
        #[cfg(test)]
        BANDED_DRAWS.with(|draws| draws.set(draws.get() + 1));
        let coverage_stride = width as usize;
        let mut coverage_bands = exact_coverage.as_deref_mut().map(|coverage| {
            coverage[first_y * coverage_stride..end_y * coverage_stride]
                .chunks_mut(coverage_stride * ROWS_PER_BAND)
        });
        let bands = color
            .chunks_mut(row_stride * ROWS_PER_BAND)
            .zip(rows.chunks(ROWS_PER_BAND))
            .map(|(color, band)| {
                let coverage = coverage_bands
                    .as_mut()
                    .map(|bands| bands.next().expect("coverage rows match color rows"));
                (color, band, coverage)
            });
        let banded = band_pool::drain(bands, |(color, band, coverage)| {
            shade_band(color, coverage, band)
        });
        // Bands report in claim order; the inline lane below names the first
        // failing pixel in scan order. No refusal reads destination bytes,
        // so the bands' partial writes cannot change which pixel fails, and
        // a refused draw discards these bytes.
        match banded {
            Ok(()) => return Ok(()),
            Err(error) => band_error = Some(error),
        }
    }

    let inline = raster_triangle_scalar(
        bytes,
        format,
        width,
        triangle,
        rows,
        shading,
        base_inputs,
        shade,
        texture_planes,
        texture,
        perspective,
        blend_state,
        stages,
        evaluation,
        fragment_program,
        incremental_texture_planes,
        use_span_programs,
        prepared_sampler,
        prepared_sampler1,
        sampling.convert,
        lod,
        exact_coverage,
        depth,
        0,
    );
    if let Some(band_error) = band_error {
        assert!(
            inline.is_err(),
            "a band refused a draw the inline lane completes: {band_error:?}"
        );
    }
    inline
}

#[derive(Clone, Copy)]
enum RawTriangleFragmentProgram {
    GenericTerminal(TriangleCombiner),
    ShadeAlphaRgba16,
    FullCoverageRgba16(FullCoverageRgba16Program),
    EnvTexelLerpSourceOverRgba16(EnvTexelLerpSourceOverRgba16Program),
    CoverageFogRgba16(CoverageFogRgba16Program),
    CoverageFogRgba16GenericTerminal(CoverageFogRgba16Program),
    FogNoiseRgba16(FogNoiseRgba16Program),
    FogNoiseRgba16GenericTerminal(FogNoiseRgba16Program),
    SourceOverRgba16(SourceOverProgram),
    ShadePassthroughRgba16(ShadePassthroughProgram),
}

impl RawTriangleFragmentProgram {
    const fn reads_shade(self) -> bool {
        match self {
            Self::FullCoverageRgba16(_) | Self::EnvTexelLerpSourceOverRgba16(_) => false,
            Self::SourceOverRgba16(program) => {
                !matches!(program.combiner.shade_reads(), ClosedShadeReads::None)
            }
            _ => true,
        }
    }
}

#[derive(Clone, Copy)]
enum TriangleCombiner {
    Generic,
    PreparedTwoCycle(PreparedTwoCycleCombiner),
}

impl TriangleCombiner {
    fn combine(
        self,
        params: CombineParams,
        inputs: crate::CombinerInputs,
        texel: [u8; 4],
        evaluation: TexrectCombinerEvaluation,
    ) -> [u8; 4] {
        match self {
            Self::Generic => combine_one_texel(params, inputs, texel, evaluation),
            Self::PreparedTwoCycle(prepared) => {
                combine_one_texel_prepared_two_cycle(prepared, inputs, texel)
            }
        }
    }
}

fn combine_texel_rgb_times_shade_alpha(inputs: crate::CombinerInputs, texel: [u8; 4]) -> [u8; 4] {
    combine_texel_rgb_times_shade_alpha_parts(inputs.shade_color[3], texel)
}

#[inline]
fn combine_texel_rgb_times_shade_alpha_parts(shade_alpha: f32, texel: [u8; 4]) -> [u8; 4] {
    // The one-cycle combiner selects texel0 RGB times interpolated shade alpha,
    // with no wrap-clamp overflow; alpha passes through from texel0.
    let scale = |channel| (f32::from(channel) * shade_alpha).round() as u8;
    [scale(texel[0]), scale(texel[1]), scale(texel[2]), texel[3]]
}

fn select_fragment_program(
    format: ColorTargetFormat,
    triangle: &RawTriangle,
    shading: TexrectShading,
    blend_state: crate::BlendModeState,
    evaluation: TexrectCombinerEvaluation,
    selection: FragmentProgramSelection,
) -> RawTriangleFragmentProgram {
    let textured = triangle.flags().textured();
    let full_coverage = FullCoverageRgba16Program::try_admit(
        format,
        shading.combine(),
        blend_state.other_mode,
        evaluation,
        textured,
    );
    let env_texel_lerp_source_over = EnvTexelLerpSourceOverRgba16Program::try_admit(
        format,
        shading,
        blend_state,
        evaluation,
        textured,
    );
    let coverage_fog = CoverageFogRgba16Program::try_admit(
        format,
        shading.combine(),
        blend_state.other_mode,
        evaluation,
        triangle.flags().shaded(),
        textured,
    );
    let fog_noise = FogNoiseRgba16Program::try_admit(
        format,
        shading.combine(),
        blend_state.other_mode,
        evaluation,
        triangle.flags().shaded(),
        textured,
    );
    let source_over = SourceOverProgram::try_admit(
        format,
        shading,
        blend_state,
        evaluation,
        triangle.flags().shaded(),
        textured,
    );
    let shade_passthrough = ShadePassthroughProgram::try_admit(
        format,
        shading,
        blend_state,
        evaluation,
        triangle.flags().shaded(),
    );
    let shade_alpha = format == ColorTargetFormat::Rgba16
        && evaluation == TexrectCombinerEvaluation::OneCycle
        && shading.combine() == CombineParams::from_wire(0xfc15_fe2b, 0xffff_f3f9)
        && matches!(blend_state.other_mode.high(), 0x0008_acff | 0x0008_8cff)
        && blend_state.other_mode.low() == 0x0f0a_7008
        && triangle.flags().shaded()
        && textured;
    let generic = || {
        RawTriangleFragmentProgram::GenericTerminal(match evaluation {
            TexrectCombinerEvaluation::TwoCycle if prepared_combiner_enabled() => {
                TriangleCombiner::PreparedTwoCycle(PreparedTwoCycleCombiner::new(shading.combine()))
            }
            _ => TriangleCombiner::Generic,
        })
    };
    match selection {
        FragmentProgramSelection::AdmitExact if exact_fragment_programs_enabled() => full_coverage
            .map(RawTriangleFragmentProgram::FullCoverageRgba16)
            .or_else(|| {
                env_texel_lerp_source_over
                    .map(RawTriangleFragmentProgram::EnvTexelLerpSourceOverRgba16)
            })
            .or_else(|| coverage_fog.map(RawTriangleFragmentProgram::CoverageFogRgba16))
            .or_else(|| fog_noise.map(RawTriangleFragmentProgram::FogNoiseRgba16))
            .or_else(|| shade_alpha.then_some(RawTriangleFragmentProgram::ShadeAlphaRgba16))
            .or_else(|| source_over.map(RawTriangleFragmentProgram::SourceOverRgba16))
            .or_else(|| shade_passthrough.map(RawTriangleFragmentProgram::ShadePassthroughRgba16))
            .unwrap_or_else(generic),
        FragmentProgramSelection::AdmitExact => coverage_fog
            .map(RawTriangleFragmentProgram::CoverageFogRgba16GenericTerminal)
            .or_else(|| fog_noise.map(RawTriangleFragmentProgram::FogNoiseRgba16GenericTerminal))
            .unwrap_or_else(generic),
        #[cfg(test)]
        FragmentProgramSelection::GenericOracle => generic(),
        #[cfg(test)]
        FragmentProgramSelection::FogNoiseGenericTerminalOracle => fog_noise
            .map(RawTriangleFragmentProgram::FogNoiseRgba16GenericTerminal)
            .unwrap_or_else(generic),
    }
}

#[derive(Clone, Copy)]
struct FullCoverageRgba16Program;

impl FullCoverageRgba16Program {
    fn try_admit(
        format: ColorTargetFormat,
        combine: CombineParams,
        other_mode: OtherMode,
        evaluation: TexrectCombinerEvaluation,
        textured: bool,
    ) -> Option<Self> {
        (format == ColorTargetFormat::Rgba16
            && combine.low() == 0xfc30_9661
            && combine.high() == 0x552e_ff7f
            && other_mode.high() == 0x0008_ecef
            && other_mode.low() == 0x0050_4240
            && evaluation == TexrectCombinerEvaluation::OneCycle
            && textured)
            .then_some(Self)
    }
}

#[derive(Clone, Copy)]
struct CoverageFogRgba16Program;

impl CoverageFogRgba16Program {
    fn try_admit(
        format: ColorTargetFormat,
        combine: CombineParams,
        other_mode: OtherMode,
        evaluation: TexrectCombinerEvaluation,
        shaded: bool,
        textured: bool,
    ) -> Option<Self> {
        (format == ColorTargetFormat::Rgba16
            && combine.low() == 0xfc15_fea3
            && combine.high() == 0xf00f_f23f
            && matches!(other_mode.high(), 0x0018_ac8f | 0x0018_acff | 0x0018_acef)
            && other_mode.low() == 0x0f0a_7008
            && evaluation == TexrectCombinerEvaluation::TwoCycle
            && shaded
            && textured)
            .then_some(Self)
    }
}

#[derive(Clone, Copy)]
struct FogNoiseRgba16Program;

impl FogNoiseRgba16Program {
    fn try_admit(
        format: ColorTargetFormat,
        combine: CombineParams,
        other_mode: OtherMode,
        evaluation: TexrectCombinerEvaluation,
        shaded: bool,
        textured: bool,
    ) -> Option<Self> {
        (format == ColorTargetFormat::Rgba16
            && combine.low() == 0xfc15_96a3
            && combine.high() == 0xf0ff_fe38
            && other_mode.high() == 0x0018_acef
            && other_mode.low() == 0x0050_4240
            && evaluation == TexrectCombinerEvaluation::TwoCycle
            && shaded
            && textured)
            .then_some(Self)
    }

    /// Closed terminal for this exact program. The admitted mode supplies a
    /// full fragment, performs no coverage-to-alpha or alpha compare, stores
    /// `CVG_DST_FULL`, and has disabled RGB dither. Its threshold-seven Noise
    /// alpha dither is exactly RGBA5551 quantization/expansion. Both blender
    /// cycles select `(Combined * CombinedAlpha) + (Framebuffer * (1-A))`;
    /// cycle two's Combined is cycle one's unchanged source, so the terminal
    /// is one source-over composite against the expanded resident RGB5.
    fn write_rgba16(self, dest: &mut [u8], combined: [u8; 4]) {
        let _ = self.write_rgba16_with_coverage(dest, combined);
    }

    fn write_rgba16_with_coverage(self, dest: &mut [u8], combined: [u8; 4]) -> crate::Coverage {
        write_two_cycle_source_over_full_coverage_rgba16(dest, combined)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceOverRgba16Coverage {
    Full,
    WrapClearOnCoverage,
}

/// Closed one-cycle program for `(Environment - Texel0) * Primitive + Texel0`
/// RGB and `Texel0 * Primitive` alpha into RGBA16 source-over blending with
/// Noise alpha dither (threshold-seven endpoint), Disabled RGB dither, no
/// alpha compare, and either `CVG_DST_FULL` (without `CLR_ON_CVG`) or
/// `CVG_DST_WRAP` with `CLR_ON_CVG`.
#[derive(Clone, Copy)]
struct EnvTexelLerpSourceOverRgba16Program {
    env_times_prim_plus_half: [u32; 3],
    inv_prim_rgb: [u32; 3],
    prim_alpha: u32,
    coverage: SourceOverRgba16Coverage,
}

impl EnvTexelLerpSourceOverRgba16Program {
    fn try_admit(
        format: ColorTargetFormat,
        shading: TexrectShading,
        blend_state: crate::BlendModeState,
        evaluation: TexrectCombinerEvaluation,
        textured: bool,
    ) -> Option<Self> {
        let other_mode = blend_state.other_mode;
        let combine = shading.combine();
        const ONE_CYCLE_SLICE: bool = true;
        let combiner_matches = combine.decode_color(ColorInputSlot::A, ONE_CYCLE_SLICE)
            == ColorInput::Environment
            && combine.decode_color(ColorInputSlot::B, ONE_CYCLE_SLICE) == ColorInput::Texel0
            && combine.decode_color(ColorInputSlot::C, ONE_CYCLE_SLICE) == ColorInput::Primitive
            && combine.decode_color(ColorInputSlot::D, ONE_CYCLE_SLICE) == ColorInput::Texel0
            && combine.decode_alpha(AlphaInputSlot::A, ONE_CYCLE_SLICE) == AlphaInput::Texel0
            && combine.decode_alpha(AlphaInputSlot::B, ONE_CYCLE_SLICE) == AlphaInput::Zero
            && combine.decode_alpha(AlphaInputSlot::C, ONE_CYCLE_SLICE) == AlphaInput::Primitive
            && combine.decode_alpha(AlphaInputSlot::D, ONE_CYCLE_SLICE) == AlphaInput::Zero;
        let source_over_cycle = blend_state.cycle(0)
            == ResolvedBlendCycle {
                p: BlendColorInput::Combined,
                a: BlendAlphaInput::Combined,
                m: BlendColorInput::Framebuffer,
                b: BlendBInput::OneMinusA,
            };
        let mode_matches = format == ColorTargetFormat::Rgba16
            && evaluation == TexrectCombinerEvaluation::OneCycle
            && textured
            && other_mode.cycle_type() == CycleType::OneCycle
            && other_mode.rgb_dither() == RgbDither::Disabled
            && other_mode.alpha_dither() == AlphaDither::Noise
            && other_mode.alpha_compare() == AlphaCompare::None
            && !other_mode.coverage_times_alpha()
            && !other_mode.alpha_coverage_select()
            && other_mode.image_read_enabled()
            && other_mode.force_blend()
            && source_over_cycle;
        if !(combiner_matches && mode_matches) {
            return None;
        }
        let coverage = match (
            other_mode.clear_on_coverage(),
            other_mode.coverage_destination(),
        ) {
            (false, CoverageDestination::Full) => SourceOverRgba16Coverage::Full,
            (true, CoverageDestination::Wrap) => SourceOverRgba16Coverage::WrapClearOnCoverage,
            _ => return None,
        };
        let env = shading.env_color_rgba8();
        let prim = shading.prim_color_rgba8();
        Some(Self {
            env_times_prim_plus_half: [
                u32::from(env[0]) * u32::from(prim[0]) + 127,
                u32::from(env[1]) * u32::from(prim[1]) + 127,
                u32::from(env[2]) * u32::from(prim[2]) + 127,
            ],
            inv_prim_rgb: [
                255 - u32::from(prim[0]),
                255 - u32::from(prim[1]),
                255 - u32::from(prim[2]),
            ],
            prim_alpha: u32::from(prim[3]),
            coverage,
        })
    }

    #[inline]
    fn combine(self, texel: [u8; 4]) -> [u8; 4] {
        [
            ((self.env_times_prim_plus_half[0] + u32::from(texel[0]) * self.inv_prim_rgb[0]) / 255)
                as u8,
            ((self.env_times_prim_plus_half[1] + u32::from(texel[1]) * self.inv_prim_rgb[1]) / 255)
                as u8,
            ((self.env_times_prim_plus_half[2] + u32::from(texel[2]) * self.inv_prim_rgb[2]) / 255)
                as u8,
            ((u32::from(texel[3]) * self.prim_alpha + 127) / 255) as u8,
        ]
    }

    #[inline]
    fn write_rgba16(self, dest: &mut [u8], texel: [u8; 4]) {
        let combined = self.combine(texel);
        match self.coverage {
            SourceOverRgba16Coverage::Full => {
                let _ = write_source_over_full_coverage_rgba16(dest, combined);
            }
            SourceOverRgba16Coverage::WrapClearOnCoverage => {
                // Without exact per-pixel coverage, full-coverage fragments always
                // wrap against 1..=8 memory coverage and preserve bit 0.
                write_source_over_rgba16(dest, combined, u16::from(dest[1] & 1));
            }
        }
    }

    #[inline]
    fn write_rgba16_with_coverage(
        self,
        dest: &mut [u8],
        texel: [u8; 4],
        primitive_coverage: crate::Coverage,
        memory_coverage: crate::Coverage,
    ) -> crate::Coverage {
        match self.coverage {
            SourceOverRgba16Coverage::Full => {
                let combined = self.combine(texel);
                write_source_over_full_coverage_rgba16(dest, combined)
            }
            SourceOverRgba16Coverage::WrapClearOnCoverage => {
                let sum = primitive_coverage.count() + memory_coverage.count();
                let wraps = sum > crate::Coverage::FULL.count();
                let destination = crate::Coverage::new(if wraps {
                    sum - crate::Coverage::FULL.count()
                } else {
                    sum
                });
                let stored_bit = (destination.stored() >> 2) & 1;
                if !wraps {
                    dest[1] = (dest[1] & !1) | stored_bit;
                    return destination;
                }
                let combined = self.combine(texel);
                write_source_over_rgba16(dest, combined, u16::from(stored_bit));
                destination
            }
        }
    }
}

/// Shared closed terminal for the admitted source-over RGBA16 programs.
/// Truncates CombinedAlpha to five bits (Noise alpha-dither endpoint), blends
/// against expanded resident RGB5, and writes the caller-selected stored
/// coverage bit.
#[inline]
fn write_source_over_rgba16(dest: &mut [u8], combined: [u8; 4], stored_coverage_bit: u16) {
    let alpha_five = combined[3] >> 3;
    write_source_over_weighted_rgba16(
        dest,
        combined,
        (alpha_five << 3) | (alpha_five >> 2),
        stored_coverage_bit,
    );
}

/// Source-over of `combined`'s RGB onto the expanded resident RGB5 with
/// `weight` as the blender's `A`, packed with the given stored coverage bit.
/// The integer form equals the generic blender's `f32` composite and its
/// round-half-away for every weight (`tests/closed_programs.rs`).
#[inline(always)]
fn write_source_over_weighted_rgba16(
    dest: &mut [u8],
    combined: [u8; 4],
    weight: u8,
    stored_coverage_bit: u16,
) {
    let resident = u16::from_be_bytes([dest[0], dest[1]]);
    let expand_five = |five: u16| -> u32 { u32::from(five) << 3 };
    let alpha = u32::from(weight);
    let blend = |source: u8, destination_five: u16| -> u16 {
        let source = u32::from(source);
        let destination = expand_five(destination_five);
        ((source * alpha + destination * (255 - alpha) + 127) / 255) as u16
    };
    let red = blend(combined[0], (resident >> 11) & 0x1f);
    let green = blend(combined[1], (resident >> 6) & 0x1f);
    let blue = blend(combined[2], (resident >> 1) & 0x1f);
    let packed =
        ((red >> 3) << 11) | ((green >> 3) << 6) | ((blue >> 3) << 1) | stored_coverage_bit;
    dest.copy_from_slice(&packed.to_be_bytes());
}

/// Shared closed terminal for one-cycle full-coverage source-over programs.
fn write_source_over_full_coverage_rgba16(dest: &mut [u8], combined: [u8; 4]) -> crate::Coverage {
    write_source_over_rgba16(dest, combined, 1);
    crate::Coverage::FULL
}

/// Two-cycle source-over (`G_RM_XLU_SURF; G_RM_XLU_SURF2`) with an explicit
/// post-alpha-dither weight.
#[inline(always)]
fn write_two_cycle_source_over_weighted_rgba16(
    dest: &mut [u8],
    combined: [u8; 4],
    weight: u8,
    stored_coverage_bit: u16,
) {
    let resident = u16::from_be_bytes([dest[0], dest[1]]);
    let a = crate::combiner::combiner_u8_norm_f32(weight);
    let inv = 1.0 - a;
    let blend2 = |source: u8, destination_five: u16| -> u16 {
        let dst = f32::from(destination_five << 3);
        let c0 = f32::from(source) * a + dst * inv;
        u16::from(crate::blend::round_clamp_u8(c0 * a + dst * inv))
    };
    let red = blend2(combined[0], (resident >> 11) & 0x1f);
    let green = blend2(combined[1], (resident >> 6) & 0x1f);
    let blue = blend2(combined[2], (resident >> 1) & 0x1f);
    let packed =
        ((red >> 3) << 11) | ((green >> 3) << 6) | ((blue >> 3) << 1) | stored_coverage_bit;
    dest.copy_from_slice(&packed.to_be_bytes());
}

/// Two-cycle source-over (`G_RM_XLU_SURF; G_RM_XLU_SURF2`) closed terminal:
/// Cycle 0 blends `combined` against destination RGB (`c5 << 3`), then Cycle 1
/// blends Cycle 0's output against the same destination RGB.
fn write_two_cycle_source_over_full_coverage_rgba16(
    dest: &mut [u8],
    combined: [u8; 4],
) -> crate::Coverage {
    let alpha_five = combined[3] >> 3;
    let weight = (alpha_five << 3) | (alpha_five >> 2);
    write_two_cycle_source_over_weighted_rgba16(dest, combined, weight, 1);
    crate::Coverage::FULL
}

/// Exact shared algebra of the closed `fc15fea3/f00ff23f` and
/// `fc1596a3/f0fffe38` programs. Both decode to `Texel0 * ShadeAlpha` for
/// cycle-zero RGB and carry `Texel0Alpha`; cycle one lerps that RGB toward
/// Environment by Primitive and multiplies alpha by PrimitiveAlpha. Every
/// operand is in `[0, 1]`, so the generic combiner's cross-cycle wrap and
/// final wrap-clamp stages are identities for both closed programs.
fn combine_fog_lerp(inputs: crate::CombinerInputs, texel: [u8; 4]) -> [u8; 4] {
    combine_fog_lerp_parts(
        inputs.env_color,
        inputs.prim_color,
        inputs.shade_color[3],
        texel,
    )
}

#[inline]
fn combine_fog_lerp_parts(
    env_color: [f32; 4],
    prim_color: [f32; 4],
    shade_alpha: f32,
    texel: [u8; 4],
) -> [u8; 4] {
    let texel = texel.map(|channel| f32::from(channel) / 255.0);
    let first_rgb = [
        texel[0] * shade_alpha,
        texel[1] * shade_alpha,
        texel[2] * shade_alpha,
    ];
    let combined = [
        (env_color[0] - first_rgb[0]) * prim_color[0] + first_rgb[0],
        (env_color[1] - first_rgb[1]) * prim_color[1] + first_rgb[1],
        (env_color[2] - first_rgb[2]) * prim_color[2] + first_rgb[2],
        texel[3] * prim_color[3],
    ];
    combined.map(|channel| (channel * 255.0).round() as u8)
}

/// Exact algebra of the closed `fc309661/552eff7f` one-cycle program:
/// `(Primitive - Environment) * Texel0 + Environment` for RGB and
/// `Texel0Alpha * PrimitiveAlpha` for alpha.
fn combine_full_coverage(inputs: crate::CombinerInputs, texel: [u8; 4]) -> [u8; 4] {
    combine_full_coverage_parts(inputs.env_color, inputs.prim_color, texel)
}

#[inline]
fn combine_full_coverage_parts(
    env_color: [f32; 4],
    prim_color: [f32; 4],
    texel: [u8; 4],
) -> [u8; 4] {
    let texel = texel.map(|channel| f32::from(channel) / 255.0);
    let mut combined = [0.0; 4];
    for channel in 0..3 {
        let product = (prim_color[channel] - env_color[channel]) * texel[channel];
        combined[channel] = product + env_color[channel];
    }
    combined[3] = texel[3] * prim_color[3];
    combined.map(|channel| (channel.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// Exact terminal stages for the same closed program on RGBA16.
/// `CVG_X_ALPHA` reduces full coverage from the quantized combined alpha;
/// zero coverage discards, while `CVG_DST_CLAMP` with `FORCE_BL` and
/// image-read disabled stores full coverage (memory coverage reads as 8,
/// `crate::coverage::memory_coverage`). `ALPHA_CVG_SEL` and alpha dither
/// feed only alpha, which this program's blender does not select. Its RGB
/// output is Combined, so neither destination color nor blender arithmetic
/// is observable.
fn write_coverage_fog_rgba16(dest: &mut [u8], combined: [u8; 4]) {
    let _ = write_alpha_weighted_rgba16_with_coverage(
        dest,
        combined,
        crate::Coverage::FULL,
        crate::Coverage::FULL,
    );
}

fn write_alpha_weighted_rgba16_with_coverage(
    dest: &mut [u8],
    combined: [u8; 4],
    primitive_coverage: crate::Coverage,
    memory_coverage: crate::Coverage,
) -> crate::Coverage {
    if primitive_coverage.times_alpha(combined[3]).count() == 0 {
        return memory_coverage;
    }
    let packed = (u16::from(combined[0] >> 3) << 11)
        | (u16::from(combined[1] >> 3) << 6)
        | (u16::from(combined[2] >> 3) << 1)
        | 1;
    dest.copy_from_slice(&packed.to_be_bytes());
    crate::Coverage::FULL
}

#[cfg(test)]
fn generic_coverage_fog_rgba16_oracle(
    other_mode: OtherMode,
    inputs: crate::CombinerInputs,
    texel: [u8; 4],
    registers: TexrectBlendRegisters,
    resident: [u8; 2],
    column: u32,
    row: u32,
) -> [u8; 2] {
    let combined = combine_one_texel_prepared_two_cycle(
        PreparedTwoCycleCombiner::new(CombineParams::from_wire(0xfc15_fea3, 0xf00f_f23f)),
        inputs,
        texel,
    );
    let state = registers.mode_state(other_mode);
    require_blendable_mode(state).unwrap();
    let stages = TexrectFragmentStages::try_new(other_mode, registers.blend_color()).unwrap();
    let mut output = resident;
    blend_and_write_pixel(
        ColorTargetFormat::Rgba16,
        &mut output,
        combined,
        state,
        stages,
        column,
        row,
    )
    .unwrap();
    output
}

#[allow(clippy::too_many_arguments)]
fn raster_triangle_scalar<S: TmemByteSource + ?Sized>(
    bytes: &mut [u8],
    format: ColorTargetFormat,
    width: u32,
    triangle: &RawTriangle,
    rows: &[triangle_span::CoveredRow],
    shading: TexrectShading,
    base_inputs: crate::CombinerInputs,
    shade: Option<[triangle_span::AttributePlane; 4]>,
    texture_planes: Option<[triangle_span::AttributePlane; 3]>,
    texture: Option<RawTriangleTexture<'_, S>>,
    perspective: bool,
    blend_state: crate::BlendModeState,
    stages: TexrectFragmentStages,
    evaluation: TexrectCombinerEvaluation,
    fragment_program: RawTriangleFragmentProgram,
    incremental_texture_planes: bool,
    use_span_programs: bool,
    prepared_sampler: Option<PreparedTextureSampler>,
    prepared_sampler1: Option<(PreparedTextureSampler, TmemFirstRowParity)>,
    convert: Option<crate::state::CombinerConstantRegisters>,
    lod: Option<LodInput<'_, S>>,
    mut exact_coverage: Option<&mut [u8]>,
    mut depth: Option<RawTriangleDepth<'_>>,
    base_y: u32,
) -> Result<(), TexrectExecutionError> {
    let noise = shading.fragment_noise();
    if depth.is_none()
        && noise.is_none()
        && prepared_sampler1.is_none()
        && lod.is_none()
        && format == ColorTargetFormat::Rgba16
        && incremental_texture_planes
        && !force_exact_stepping()
        && !crate::combiner::census::enabled()
        && use_span_programs
    {
        let span_texture = match (prepared_sampler, texture.as_ref(), texture_planes) {
            (Some(sampler), Some(binding), Some(planes)) => Some(span_programs::SpanTexture {
                planes,
                perspective,
                sampler,
                tmem: binding.tmem,
                first_row_parity: first_row_parity(binding.tile),
            }),
            _ => None,
        };
        let draw = span_programs::SpanDraw {
            antialias: blend_state.other_mode.antialias_enabled(),
            width,
            triangle,
            rows,
            base_y,
            shade,
            texture: span_texture,
        };
        if let Some(result) = span_programs::try_raster(
            draw,
            bytes,
            exact_coverage.as_deref_mut(),
            fragment_program,
            base_inputs,
            blend_state,
            stages,
        ) {
            return result;
        }
    }
    let mut bound_sampler = match (prepared_sampler, texture.as_ref()) {
        (Some(sampler), Some(binding)) => Some(sampler.bind(binding.tmem)),
        (None, _) => None,
        (Some(_), None) => {
            unreachable!("a prepared sampler is admitted only with a texture binding")
        }
    };
    let mut bound_sampler1 = match (prepared_sampler1, texture.as_ref()) {
        (Some((sampler1, parity1)), Some(binding)) => Some((sampler1.bind(binding.tmem), parity1)),
        (None, _) => None,
        (Some(_), None) => {
            unreachable!("a prepared secondary sampler is admitted only with a texture binding")
        }
    };
    let mut bound_lod = lod.map(LodInput::bind);
    let samples_texel1 =
        prepared_sampler1.is_some() || lod.is_some_and(|lod| lod.raster.usage().needs_tile1());
    let texel_source = texture.is_some() || lod.is_some();
    let depth_source: Option<TriangleDepthSource> = depth.as_ref().and_then(|d| d.source(triangle));
    let depth_plane_only = match depth_source {
        Some(TriangleDepthSource::PixelPlane { plane, .. }) => Some(plane),
        _ => None,
    };
    // Hoisted out of the pixel loop: this is the per-PIXEL path, and a live
    // lane is measuring frame rate. `enabled()` is itself a `OnceLock` read,
    // but binding it here keeps even that out of the inner loop.
    let census_pixels = crate::combiner::census::enabled();
    let prepared_terminal = PreparedFragmentTerminal::new(format, blend_state, stages);
    debug_assert!(
        !blend_state.other_mode.coverage_times_alpha()
            || !depth.as_ref().is_some_and(|d| d.compare)
            || matches!(fragment_program, RawTriangleFragmentProgram::GenericTerminal(_)),
        "alpha-scaled depth wrap requires the pre-depth combiner",
    );
    // The prepared combiner folds LOD_FRACTION into a per-draw constant, so
    // a per-pixel LOD stage evaluates through the generic combiner.
    let prepared_combiner = (matches!(
        fragment_program,
        RawTriangleFragmentProgram::GenericTerminal(_)
    ) && prepared_combiner_enabled()
        && lod.is_none())
    .then(|| {
        PreparedCombiner::new_with_texel1(
            shading.combine(),
            base_inputs,
            matches!(evaluation, TexrectCombinerEvaluation::TwoCycle),
            shade.is_none(),
            prepared_sampler1.is_none(),
        )
    });
    // Skip per-pixel shade plane stepping and centroid conversion when neither
    // the combiner nor the blender (`A = Shade`) reads Shade (and pixel census
    // is inactive).
    let reads_shade = blend_state_reads_shade_alpha(blend_state)
        || match prepared_combiner {
            Some(combiner) => combiner.reads_shade(),
            None => fragment_program.reads_shade(),
        };
    let shade = if reads_shade || census_pixels {
        shade
    } else {
        None
    };
    // Hoisted for the same reason as `census_pixels`: this is the per-PIXEL
    // path. Outside tests this is a compile-time `false` and every use below
    // folds away, leaving the loop exactly as it was.
    let exact_stepping = force_exact_stepping();
    // Distinct texels THIS triangle samples, for the spatial-variation
    // question the whole-frame luma histogram cannot answer. Only allocated
    // when the census is on.
    // Only for a TEXTURED triangle: an untextured one samples nothing, and
    // recording its empty set as "1 distinct texel" would put correct
    // untextured geometry in the bucket that means "flat despite a
    // texture" -- the exact bucket the measurement turns on.
    let mut distinct_texels = if census_pixels && texture.is_some() {
        Some(std::collections::HashSet::new())
    } else {
        None
    };
    // The S/T range this triangle actually requested, in S10.5 raw units,
    // tracked alongside the distinct-texel count so a one-texel triangle can
    // be attributed to constant COORDINATES rather than to collapsing
    // ADDRESSING without a further run.
    let mut coordinate_range: Option<(i16, i16, i16, i16)> = None;
    let bytes_per_pixel = format.bytes_per_pixel() as usize;
    let first_row_parity = texture
        .as_ref()
        .map(|texture| first_row_parity(texture.tile));
    for row in rows {
        let attribute_samples = row.samples(triangle);
        let attribute_span = triangle_span::AttributeSpanRow::new(triangle, row.y as i32);
        // The RDP latches one masked attribute origin per scanline. Adjacent
        // covered integer pixels therefore advance by the masked X slope;
        // a coverage hole restarts from the row latch.
        let mut previous_x: Option<u32> = None;
        let mut shade_span_values: Option<[i64; 4]> = None;
        let mut texture_values: Option<[i64; 3]> = None;
        let mut depth_span_value: Option<i64> = None;
        for x in row.x0..row.x1 {
            let Some(coverage_mask) = attribute_samples
                .fragment_mask(x as i32, blend_state.other_mode.antialias_enabled())
            else {
                previous_x = None;
                shade_span_values = None;
                texture_values = None;
                depth_span_value = None;
                continue;
            };
            let primitive_coverage = exact_coverage.as_ref().map(|_| coverage_mask.coverage());
            let continues_run =
                previous_x.is_some_and(|previous| previous.checked_add(1) == Some(x));
            // `continues_run && !exact_stepping`: under the test-only exact
            // arm every pixel takes the run-BREAK branch, which is the exact
            // span formula. Outside tests `exact_stepping` is a compile-time
            // `false` and this is the original condition.
            let continues_run = continues_run && !exact_stepping;
            shade_span_values = match (shade, shade_span_values, continues_run) {
                (Some(planes), Some(values), true) => Some([
                    triangle_span::AttributeSpanRow::step(planes[0], values[0]),
                    triangle_span::AttributeSpanRow::step(planes[1], values[1]),
                    triangle_span::AttributeSpanRow::step(planes[2], values[2]),
                    triangle_span::AttributeSpanRow::step(planes[3], values[3]),
                ]),
                (Some(planes), _, _) => Some([
                    attribute_span.interpolate(planes[0], x as i32),
                    attribute_span.interpolate(planes[1], x as i32),
                    attribute_span.interpolate(planes[2], x as i32),
                    attribute_span.interpolate(planes[3], x as i32),
                ]),
                (None, _, _) => None,
            };
            texture_values = if incremental_texture_planes {
                match (texture_planes, texture_values, continues_run) {
                    (Some(planes), Some(values), true) => Some([
                        triangle_span::AttributeSpanRow::step(planes[0], values[0]),
                        triangle_span::AttributeSpanRow::step(planes[1], values[1]),
                        triangle_span::AttributeSpanRow::step(planes[2], values[2]),
                    ]),
                    (Some(planes), _, _) => Some([
                        attribute_span.interpolate(planes[0], x as i32),
                        attribute_span.interpolate(planes[1], x as i32),
                        attribute_span.interpolate(planes[2], x as i32),
                    ]),
                    (None, _, _) => None,
                }
            } else {
                None
            };
            depth_span_value = match (depth_plane_only, depth_span_value, continues_run) {
                (Some(plane), Some(value), true) => {
                    Some(triangle_span::AttributeSpanRow::step_depth(plane, value))
                }
                (Some(plane), _, _) => Some(attribute_span.interpolate_depth(plane, x as i32)),
                (None, _, _) => None,
            };
            previous_x = Some(x);
            let (inputs, shade_alpha_u8) = match shade {
                Some(planes) => {
                    let values =
                        shade_span_values.expect("a shaded triangle carries span-latched values");
                    let first_coverage_bit = coverage_mask.0.trailing_zeros();
                    let shade_alpha_u8 = triangle_span::AttributeSpanRow::shade_component(
                        planes[3],
                        values[3],
                        first_coverage_bit,
                    );
                    let shade_color = [
                        crate::combiner::combiner_u8_norm_f32(
                            triangle_span::AttributeSpanRow::shade_component(
                                planes[0],
                                values[0],
                                first_coverage_bit,
                            ),
                        ),
                        crate::combiner::combiner_u8_norm_f32(
                            triangle_span::AttributeSpanRow::shade_component(
                                planes[1],
                                values[1],
                                first_coverage_bit,
                            ),
                        ),
                        crate::combiner::combiner_u8_norm_f32(
                            triangle_span::AttributeSpanRow::shade_component(
                                planes[2],
                                values[2],
                                first_coverage_bit,
                            ),
                        ),
                        crate::combiner::combiner_u8_norm_f32(shade_alpha_u8),
                    ];
                    (
                        crate::CombinerInputs {
                            shade_color,
                            ..base_inputs
                        },
                        shade_alpha_u8,
                    )
                }
                // An unshaded triangle reads `base_inputs`' zero shade.
                None => (base_inputs, 0),
            };
            // **The texel, sampled through the shared prepared sampler.** It
            // is bound to whichever TMEM image the caller selected and keeps
            // shift/mask/mirror/clamp addressing, validity checks, format,
            // TLUT decode, and OtherMode filter selection in one mechanism.
            //
            // `[0; 4]` for an untextured triangle is not a substitution: the
            // admission above refused every `Texel0`-reading selector for
            // one, so nothing reads it.
            let mut lod_fraction = None;
            let (texel, texel1) = match (texel_source, texture_planes) {
                (true, Some(planes)) => {
                    // Texture coordinates begin at the RDP's integer-pixel
                    // span latch and advance by its masked X slope.
                    let stw = if incremental_texture_planes {
                        texture_values
                            .expect("a textured triangle carries incremental S/T/W values")
                    } else {
                        [
                            attribute_span.interpolate(planes[0], x as i32),
                            attribute_span.interpolate(planes[1], x as i32),
                            attribute_span.interpolate(planes[2], x as i32),
                        ]
                    };
                    let (s, t) = triangle_span::texture_coordinates_s10_5(stw, perspective);
                    if census_pixels {
                        coordinate_range = Some(match coordinate_range {
                            None => (s, s, t, t),
                            Some((s_low, s_high, t_low, t_high)) => {
                                (s_low.min(s), s_high.max(s), t_low.min(t), t_high.max(t))
                            }
                        });
                    }
                    let coordinates = PointSampleCoordinates::new(
                        TextureCoordinateS10_5::from_raw(s),
                        TextureCoordinateS10_5::from_raw(t),
                    );
                    if let Some((stage, usage, samplers)) = bound_lod.as_mut() {
                        let selection = stage.select(stw, &planes);
                        lod_fraction = Some(selection.fraction.combiner_input());
                        let texel0 = if usage.needs_tile0() {
                            samplers.sample(selection.tile0, coordinates, x, row.y)?
                        } else {
                            [0; 4]
                        };
                        let texel1 = if usage.needs_tile1() {
                            samplers.sample(selection.tile1, coordinates, x, row.y)?
                        } else {
                            [0; 4]
                        };
                        (texel0, texel1)
                    } else {
                        let texel0 = match bound_sampler.as_mut() {
                            Some(sampler) => sampler
                                .sample(PointSampleRequest::new(
                                    coordinates,
                                    first_row_parity
                                        .expect("a bound texture resolved its parity above"),
                                ))
                                .map_err(|source| TexrectExecutionError::Sample {
                                    column: x,
                                    row: row.y,
                                    source,
                                })?,
                            None => [0; 4],
                        };
                        let texel1 = match bound_sampler1.as_mut() {
                            Some((sampler1, parity1)) => sampler1
                                .sample(PointSampleRequest::new(coordinates, *parity1))
                                .map_err(|source| TexrectExecutionError::Sample {
                                    column: x,
                                    row: row.y,
                                    source,
                                })?,
                            None => [0; 4],
                        };
                        (texel0, texel1)
                    }
                }
                (true, None) => {
                    return Err(TexrectExecutionError::TriangleAttributeSampleMissing {
                        column: x,
                        row: row.y,
                    })
                }
                (false, _) => ([0; 4], [0; 4]),
            };
            let (texel, texel1) = match convert {
                Some(registers) => (
                    registers.convert_texel(texel),
                    registers.convert_texel(texel1),
                ),
                None => (texel, texel1),
            };
            let inputs = match lod_fraction {
                Some(lod_fraction) => crate::CombinerInputs {
                    lod_fraction,
                    ..inputs
                },
                None => inputs,
            };
            let inputs = match noise {
                Some(noise) => crate::CombinerInputs {
                    noise: noise.unit(x, row.y),
                    ..inputs
                },
                None => inputs,
            };
            // **Diagnostic-only, and gated on the same flag as the program
            // census.** Records the two values the dominant measured program
            // multiplies together, so "the texel is wrong" and "the shade
            // alpha is flat" can be told apart from one run. Both are read
            // here, at the one place both are final: `texel` is the
            // sampler's own output and `inputs.shade_color[3]` is the
            // interpolated plane after the same clamp the combiner sees.
            if census_pixels {
                crate::combiner::census::note_pixel(
                    texel,
                    (inputs.shade_color[3] * 255.0).round() as u8,
                );
                if let Some(seen) = distinct_texels.as_mut() {
                    // Capped: the question is "is this triangle flat", and a
                    // triangle past 512 distinct texels has answered it. The
                    // cap also bounds the set on a full-screen quad.
                    if seen.len() <= 512 {
                        seen.insert(texel);
                    }
                }
            }
            // **The z-buffer decision, for a z-wired draw only.** For a
            // non-z draw (`depth` is `None`) this is skipped entirely and
            // every covered pixel writes, exactly as before. When wired, the
            // fragment's Z is compared against this pixel's depth cell under
            // the draw's `ZMODE`/`Z_CMP`, and on a pass the cell is updated
            // under `Z_UPD`. `fragment_depth` is `None` when the draw wants a
            // z source it has no value for (e.g. `G_ZS_PRIM` with no staged
            // `SetPrimDepth`); in that case the compare cannot be evaluated
            // and the draw falls back to painter's order rather than
            // fabricating a depth -- a documented, loud-by-absence fallback.
            let pixel = (row.y - base_y) as usize * width as usize + x as usize;
            let fragment_depth: Option<(u32, u16)> = match depth_source {
                Some(TriangleDepthSource::Primitive(z, dz)) => Some((z, dz)),
                Some(TriangleDepthSource::PixelPlane { plane, delta_z }) => {
                    let span_value =
                        depth_span_value.expect("a pixel-Z triangle carries a span-latched Z");
                    let working_z = triangle_span::AttributeSpanRow::depth_working_z(
                        plane,
                        span_value,
                        coverage_mask.0.trailing_zeros(),
                    );
                    Some((working_z, delta_z))
                }
                None => None,
            };
            let combine_generic = |combiner: TriangleCombiner| {
                match prepared_combiner {
                    Some(prepared) if prepared_sampler1.is_some() => {
                        prepared.combine_rgba8_pair_with_noise(
                            texel,
                            texel1,
                            inputs.shade_color,
                            inputs.noise,
                        )
                    }
                    Some(prepared) => prepared.combine_rgba8_pair_with_noise(
                        texel,
                        [0; 4],
                        inputs.shade_color,
                        inputs.noise,
                    ),
                    None => {
                        let mut eval_inputs = inputs;
                        if samples_texel1 {
                            eval_inputs.tex_val1 = [
                                f32::from(texel1[0]) / 255.0,
                                f32::from(texel1[1]) / 255.0,
                                f32::from(texel1[2]) / 255.0,
                                f32::from(texel1[3]) / 255.0,
                            ];
                        }
                        combiner.combine(shading.combine(), eval_inputs, texel, evaluation)
                    }
                }
            };
            // Only the generic program admits both Z_CMP and CVG_X_ALPHA.
            // Keep early Z rejection for draws whose coverage is independent
            // of the combiner. The reference raster tests the scaled count.
            let before_depth = match (fragment_program, primitive_coverage) {
                (RawTriangleFragmentProgram::GenericTerminal(combiner), Some(primitive))
                    if blend_state.other_mode.coverage_times_alpha()
                        && depth.as_ref().is_some_and(|d| d.compare) =>
                {
                    let combined = combine_generic(combiner);
                    let effective = prepared_terminal.pixel_coverage(primitive, combined[3]);
                    if blend_state.other_mode.antialias_enabled() && effective.count() == 0 {
                        continue;
                    }
                    Some((combined, effective))
                }
                _ => None,
            };
            let passes_depth = match (depth.as_ref(), fragment_depth) {
                (Some(d), Some((frag_z, frag_dz))) if d.compare => {
                    let DepthCell { z: mem_z, dz: mem_delta, .. } = d.cells.read(pixel);
                    let relations = crate::depth_mode::relations(
                        frag_z.min(0x3ffff),
                        frag_dz,
                        mem_z,
                        mem_delta,
                    );
                    let im_rd = blend_state.other_mode.image_read_enabled();
                    let effective = before_depth.map(|(_, cov)| cov).or(primitive_coverage);
                    let im_rd_wraps = if im_rd {
                        match (effective, exact_coverage.as_deref()) {
                            (Some(prim_cov), Some(cov_buf)) => {
                                prim_cov.count() + crate::Coverage::new(cov_buf[pixel]).count()
                                    > crate::Coverage::FULL.count()
                            }
                            _ => coverage_mask == crate::CoverageMask::FULL,
                        }
                    } else {
                        // Memory coverage reads as 8 (`crate::coverage::memory_coverage`),
                        // so any non-zero effective coverage overflows (`eff + 8 > 8`).
                        effective.map_or(true, |cov| cov.count() > 0)
                    };
                    match crate::depth_mode::depth_mode_decision(d.mode, relations, im_rd_wraps) {
                        crate::depth_mode::DepthModeDecision::Pass => true,
                        crate::depth_mode::DepthModeDecision::Reject => false,
                        crate::depth_mode::DepthModeDecision::PassWithoutInterpenetrationAdjustment => {
                            count_unadjusted_interpenetration();
                            true
                        }
                    }
                }
                // No compare requested (or no fragment Z): the fragment is
                // admitted by depth and resolves by draw order.
                _ => true,
            };
            if !passes_depth {
                continue;
            }
            let offset =
                ((row.y - base_y) as usize * width as usize + x as usize) * bytes_per_pixel;
            let wrote_color = if let Some(coverage) = exact_coverage.as_deref_mut() {
                let (destination, wrote) = match fragment_program {
                    RawTriangleFragmentProgram::FullCoverageRgba16(_) => {
                        let combined = combine_full_coverage(inputs, texel);
                        (
                            write_source_over_full_coverage_rgba16(
                                &mut bytes[offset..offset + bytes_per_pixel],
                                combined,
                            ),
                            true,
                        )
                    }
                    RawTriangleFragmentProgram::EnvTexelLerpSourceOverRgba16(program) => {
                        let prim_cov =
                            primitive_coverage.expect("exact coverage destination resolved a mask");
                        let mem_cov = crate::Coverage::new(coverage[pixel]);
                        // `EnvTexelLerpSourceOverRgba16` has `AlphaCompare::None` and
                        // `!CVG_X_ALPHA`, so neither `Full` nor non-wrapping `CLR_ON_CVG`
                        // suppresses depth writes (paraLLEl-RDP `memory_interfacing.h:553-558`).
                        (
                            program.write_rgba16_with_coverage(
                                &mut bytes[offset..offset + bytes_per_pixel],
                                texel,
                                prim_cov,
                                mem_cov,
                            ),
                            true,
                        )
                    }
                    RawTriangleFragmentProgram::CoverageFogRgba16(_) => {
                        let combined = combine_fog_lerp(inputs, texel);
                        let prim_cov =
                            primitive_coverage.expect("exact coverage destination resolved a mask");
                        let wrote = prim_cov.times_alpha(combined[3]).count() != 0;
                        (
                            write_alpha_weighted_rgba16_with_coverage(
                                &mut bytes[offset..offset + bytes_per_pixel],
                                combined,
                                prim_cov,
                                crate::Coverage::new(coverage[pixel]),
                            ),
                            wrote,
                        )
                    }
                    RawTriangleFragmentProgram::FogNoiseRgba16(program) => {
                        let combined = combine_fog_lerp(inputs, texel);
                        (
                            program.write_rgba16_with_coverage(
                                &mut bytes[offset..offset + bytes_per_pixel],
                                combined,
                            ),
                            true,
                        )
                    }
                    RawTriangleFragmentProgram::CoverageFogRgba16GenericTerminal(_)
                    | RawTriangleFragmentProgram::FogNoiseRgba16GenericTerminal(_) => {
                        let combined = combine_fog_lerp(inputs, texel);
                        let outcome = prepared_terminal
                            .execute_exact_coverage_outcome_with_shade_alpha(
                                &mut bytes[offset..offset + bytes_per_pixel],
                                combined,
                                x,
                                row.y,
                                primitive_coverage
                                    .expect("exact coverage destination resolved a mask"),
                                crate::Coverage::new(coverage[pixel]),
                                shade_alpha_u8,
                            )?;
                        (outcome.destination, outcome.commit_depth)
                    }
                    RawTriangleFragmentProgram::ShadeAlphaRgba16 => {
                        // Both color selectors use the combined fragment. With image read
                        // and dithering disabled, the alpha-weighted coverage is the
                        // only part of the terminal that depends on the primitive.
                        let combined = combine_texel_rgb_times_shade_alpha(inputs, texel);
                        let prim_cov =
                            primitive_coverage.expect("exact coverage destination resolved a mask");
                        let wrote = prim_cov.times_alpha(combined[3]).count() != 0;
                        (
                            write_alpha_weighted_rgba16_with_coverage(
                                &mut bytes[offset..offset + bytes_per_pixel],
                                combined,
                                prim_cov,
                                crate::Coverage::new(coverage[pixel]),
                            ),
                            wrote,
                        )
                    }
                    RawTriangleFragmentProgram::SourceOverRgba16(program) => {
                        let combined = program.combiner.combine(
                            inputs.env_color,
                            inputs.prim_color,
                            inputs.shade_color,
                            texel,
                        );
                        (
                            program.write_with_coverage(
                                &mut bytes[offset..offset + bytes_per_pixel],
                                combined,
                                x,
                                row.y,
                                primitive_coverage
                                    .expect("exact coverage destination resolved a mask"),
                                crate::Coverage::new(coverage[pixel]),
                            ),
                            true,
                        )
                    }
                    RawTriangleFragmentProgram::ShadePassthroughRgba16(program) => {
                        let combined = ShadePassthroughProgram::COMBINER.combine(
                            inputs.env_color,
                            inputs.prim_color,
                            inputs.shade_color,
                            texel,
                        );
                        (
                            program.write_with_coverage(
                                &mut bytes[offset..offset + bytes_per_pixel],
                                combined,
                                primitive_coverage
                                    .expect("exact coverage destination resolved a mask"),
                                crate::Coverage::new(coverage[pixel]),
                            ),
                            true,
                        )
                    }
                    RawTriangleFragmentProgram::GenericTerminal(combiner) => {
                        let (combined, effective) = before_depth.unwrap_or_else(|| {
                            let combined = combine_generic(combiner);
                            let primitive = primitive_coverage.expect("exact coverage resolved a mask");
                            (combined, prepared_terminal.pixel_coverage(primitive, combined[3]))
                        });
                        let outcome = prepared_terminal.execute_with_pixel_coverage(
                            &mut bytes[offset..offset + bytes_per_pixel],
                            combined,
                            x,
                            row.y,
                            effective,
                            crate::Coverage::new(coverage[pixel]),
                            shade_alpha_u8,
                        )?;
                        (outcome.destination, outcome.commit_depth)
                    }
                };
                coverage[pixel] = destination.count();
                wrote
            } else {
                match fragment_program {
                    RawTriangleFragmentProgram::FullCoverageRgba16(_) => {
                        let combined = combine_full_coverage(inputs, texel);
                        let _ = write_source_over_full_coverage_rgba16(
                            &mut bytes[offset..offset + bytes_per_pixel],
                            combined,
                        );
                        true
                    }
                    RawTriangleFragmentProgram::EnvTexelLerpSourceOverRgba16(program) => {
                        program.write_rgba16(&mut bytes[offset..offset + bytes_per_pixel], texel);
                        true
                    }
                    RawTriangleFragmentProgram::CoverageFogRgba16(_) => {
                        let combined = combine_fog_lerp(inputs, texel);
                        write_coverage_fog_rgba16(
                            &mut bytes[offset..offset + bytes_per_pixel],
                            combined,
                        );
                        true
                    }
                    RawTriangleFragmentProgram::FogNoiseRgba16(_) => {
                        let combined = combine_fog_lerp(inputs, texel);
                        FogNoiseRgba16Program
                            .write_rgba16(&mut bytes[offset..offset + bytes_per_pixel], combined);
                        true
                    }
                    RawTriangleFragmentProgram::CoverageFogRgba16GenericTerminal(_)
                    | RawTriangleFragmentProgram::FogNoiseRgba16GenericTerminal(_) => {
                        let combined = combine_fog_lerp(inputs, texel);
                        prepared_terminal.execute_without_coverage_with_shade_alpha(
                            &mut bytes[offset..offset + bytes_per_pixel],
                            combined,
                            x,
                            row.y,
                            shade_alpha_u8,
                        )?
                    }
                    RawTriangleFragmentProgram::ShadeAlphaRgba16 => {
                        let combined = combine_texel_rgb_times_shade_alpha(inputs, texel);
                        prepared_terminal.execute_without_coverage_with_shade_alpha(
                            &mut bytes[offset..offset + bytes_per_pixel],
                            combined,
                            x,
                            row.y,
                            shade_alpha_u8,
                        )?
                    }
                    RawTriangleFragmentProgram::SourceOverRgba16(program) => {
                        let combined = program.combiner.combine(
                            inputs.env_color,
                            inputs.prim_color,
                            inputs.shade_color,
                            texel,
                        );
                        program.write(
                            &mut bytes[offset..offset + bytes_per_pixel],
                            combined,
                            x,
                            row.y,
                        );
                        true
                    }
                    RawTriangleFragmentProgram::ShadePassthroughRgba16(program) => {
                        let combined = ShadePassthroughProgram::COMBINER.combine(
                            inputs.env_color,
                            inputs.prim_color,
                            inputs.shade_color,
                            texel,
                        );
                        program.write(&mut bytes[offset..offset + bytes_per_pixel], combined);
                        true
                    }
                    RawTriangleFragmentProgram::GenericTerminal(combiner) => {
                        let combined = combine_generic(combiner);
                        prepared_terminal.execute_without_coverage_with_shade_alpha(
                            &mut bytes[offset..offset + bytes_per_pixel],
                            combined,
                            x,
                            row.y,
                            shade_alpha_u8,
                        )?
                    }
                }
            };
            // Commit depth AFTER the colour write, and only when `Z_UPD` is
            // set, the fragment survived alpha compare / AA_EN zero-coverage
            // discard (non-wrapping `CLR_ON_CVG` still commits depth), and
            // this draw carries a fragment Z.
            if wrote_color {
                if let (Some(d), Some((frag_z, frag_dz))) = (depth.as_mut(), fragment_depth) {
                    d.cells.store(pixel, DepthCell::drawn(frag_z, frag_dz));
                }
            }
        }
    }
    if let Some(seen) = distinct_texels {
        crate::combiner::census::note_triangle_distinct_texels(seen.len());
        // S10.5 raw units carry five fractional bits, so `>> 5` is the whole
        // texel count the span covered. A triangle spanning less than one
        // texel is genuinely entitled to one distinct texel; one spanning
        // many and still reading one is the defect.
        if let Some((s_low, s_high, t_low, t_high)) = coordinate_range {
            crate::combiner::census::note_triangle_spread(
                (i32::from(s_high) - i32::from(s_low)) >> 5,
                (i32::from(t_high) - i32::from(t_low)) >> 5,
                perspective,
            );
        }
    }
    Ok(())
}

/// **First-row parity comes from the tile's own T origin, not a constant** --
/// `execute_texture_rectangle`'s own rule, applied here for the identical
/// reason: the reader owes the WRITER the same parity, or the two disagree
/// about which TMEM rows carry the XOR4 bank exchange. A frozen `Even` is
/// correct only for an even T origin, and WM2000's measured sprite-strip tile
/// has `low_t.integer() == 47`, an odd one.
fn first_row_parity(tile: TexrectTileBinding) -> TmemFirstRowParity {
    if tile.size().low_t().integer() & 1 == 1 {
        TmemFirstRowParity::Odd
    } else {
        TmemFirstRowParity::Even
    }
}

mod draw_census {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::time::Duration;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    pub(super) struct Key {
        pub combine_low: u32,
        pub combine_high: u32,
        pub other_mode_high: u32,
        pub other_mode_low: u32,
        pub evaluation: u8,
        pub format: u8,
        pub textured: bool,
        pub perspective: bool,
        pub depth: bool,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct Stats {
        draws: u64,
        pixels: u64,
        elapsed_ns: u128,
        max_draw_ns: u128,
    }

    impl Stats {
        fn note(&mut self, pixels: u64, elapsed: Duration) {
            self.draws += 1;
            self.pixels += pixels;
            self.elapsed_ns += elapsed.as_nanos();
            self.max_draw_ns = self.max_draw_ns.max(elapsed.as_nanos());
        }
    }

    static CENSUS: Mutex<Option<BTreeMap<Key, Stats>>> = Mutex::new(None);

    pub(super) fn enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| crate::diag_env::diag_env_present("FN64_DRAW_CENSUS"))
    }

    pub(super) fn note(key: Key, pixels: u64, elapsed: Duration) {
        let mut guard = CENSUS.lock().expect("draw census mutex poisoned");
        let census = guard.get_or_insert_with(BTreeMap::new);
        census.entry(key).or_default().note(pixels, elapsed);
        let draws = census.values().map(|stats| stats.draws).sum::<u64>();
        if draws % 25_000 == 0 {
            report(draws, census);
        }
    }

    fn report(draws: u64, census: &BTreeMap<Key, Stats>) {
        let mut ranked = census.iter().collect::<Vec<_>>();
        ranked.sort_by(|(key_a, stats_a), (key_b, stats_b)| {
            stats_b
                .elapsed_ns
                .cmp(&stats_a.elapsed_ns)
                .then_with(|| key_a.cmp(key_b))
        });
        let total_ns = census.values().map(|stats| stats.elapsed_ns).sum::<u128>();
        let total_pixels = census.values().map(|stats| stats.pixels).sum::<u64>();
        eprintln!(
            "[fn64-draw-census] draws={draws} keys={} pixels={total_pixels} elapsed_ms={:.3}",
            census.len(),
            total_ns as f64 / 1_000_000.0,
        );
        for (rank, (key, stats)) in ranked.into_iter().take(12).enumerate() {
            let ns_per_pixel = if stats.pixels == 0 {
                0.0
            } else {
                stats.elapsed_ns as f64 / stats.pixels as f64
            };
            eprintln!(
                "[fn64-draw-census] rank={} combine={:#010x}/{:#010x} other={:#010x}/{:#010x} eval={} fmt={} textured={} perspective={} depth={} draws={} pixels={} elapsed_ms={:.3} max_draw_ms={:.3} ns_per_pixel={:.2}",
                rank + 1,
                key.combine_low,
                key.combine_high,
                key.other_mode_high,
                key.other_mode_low,
                key.evaluation,
                key.format,
                u8::from(key.textured),
                u8::from(key.perspective),
                u8::from(key.depth),
                stats.draws,
                stats.pixels,
                stats.elapsed_ns as f64 / 1_000_000.0,
                stats.max_draw_ns as f64 / 1_000_000.0,
                ns_per_pixel,
            );
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn aggregation_tracks_elapsed_pixels_draws_and_maximum() {
            let slow = Key {
                combine_low: 1,
                combine_high: 2,
                other_mode_high: 3,
                other_mode_low: 4,
                evaluation: 2,
                format: 16,
                textured: true,
                perspective: true,
                depth: false,
            };
            let mut stats = Stats::default();
            stats.note(20, Duration::from_micros(10));
            stats.note(30, Duration::from_micros(40));
            assert_eq!(stats.draws, 2);
            assert_eq!(stats.pixels, 50);
            assert_eq!(stats.elapsed_ns, 50_000);
            assert_eq!(stats.max_draw_ns, 40_000);
            assert_eq!(slow.evaluation, 2);
        }
    }
}

#[cfg(test)]
mod tests;

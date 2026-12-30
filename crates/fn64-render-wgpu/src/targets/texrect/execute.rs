use super::geometry::clip_texrect_extent_for_cycle;
use super::rank_one::RankOneCi4Rgba16;
use super::*;
use crate::combiner::PreparedCombiner;
use crate::coverage::Coverage;
use crate::targets::fragment::{combine_one_texel, DitherSample, PreparedFragmentTerminal};
use crate::targets::raw_triangle::lod::TexrectLod;

/// Per-pixel combiner state used when fractional S/T steps vary `LOD_FRACTION`
/// across pixels of a `TextureRectangle`.
#[derive(Clone, Copy)]
pub(in crate::targets) struct TexrectPerPixelLodCombiner {
    pub(in crate::targets) combine: CombineParams,
    pub(in crate::targets) base: crate::CombinerInputs,
    pub(in crate::targets) evaluation: TexrectCombinerEvaluation,
    pub(in crate::targets) lod: TexrectLod,
    pub(in crate::targets) needs_tile1: bool,
}

impl TexrectPerPixelLodCombiner {
    #[inline]
    pub(in crate::targets) fn combine_rgba8(
        self,
        texel0: [u8; 4],
        texel1: [u8; 4],
        lod_fraction: f32,
        noise: f32,
    ) -> [u8; 4] {
        let mut inputs = self.base;
        if self.needs_tile1 {
            inputs.tex_val1 = [
                f32::from(texel1[0]) / 255.0,
                f32::from(texel1[1]) / 255.0,
                f32::from(texel1[2]) / 255.0,
                f32::from(texel1[3]) / 255.0,
            ];
        }
        inputs.lod_fraction = lod_fraction;
        inputs.noise = noise;
        combine_one_texel(self.combine, inputs, texel0, self.evaluation)
    }
}

#[derive(Clone, Copy)]
enum TexrectCombiner {
    Prepared(PreparedCombiner),
    PerPixelLod(TexrectPerPixelLodCombiner),
}

/// Executes one admitted `TextureRectangle` against `candidate`, sampling
/// every texel from `tmem` -- any [`TmemByteSource`], which in practice is
/// one of exactly two images the caller chooses between by a rule this
/// function does not apply:
///
/// - a [`PendingTmemImage`](crate::tmem::PendingTmemImage), the sealed
///   post-image of the **same packet's**
///   own TMEM loads, for a packet that carries at least one load; or
/// - the durable [`PhysicalTmemState`] the coordinator holds, for a packet
///   that carries **no** load at all and therefore samples what an earlier
///   packet already published.
///
/// Generic rather than two overloads for the same reason
/// [`sample_point`] is: one addressing/validity/XOR4/TLUT path, so the two
/// images cannot disagree about a texel. The distinction survives in the
/// data, not the signature -- a sampled texel's `snapshot()` answers
/// `Proposed` for the post-image and `Committed` for durable state, and the
/// caller checks that crossing rather than trusting it.
///
/// Produces the same [`CompletedColorTargetWrite`] the fill executor
/// produces, so the two compose at the identical
/// `admit_completed_initialization` seam. `resident_bytes` carries the
/// target's current full-extent device bytes and is **required**: a texrect
/// always writes a sub-rectangle, so every pixel outside it must come from
/// real prior content. In the composed fill+texrect shape those prior bytes
/// are the fill's own output, which is why this executor runs after the fill
/// and takes its bytes as input rather than writing into a separate buffer.
///
/// `already_initialized` is the region `resident_bytes` was itself proven
/// to cover -- the fill's own claimed rectangle in the composed shape,
/// `None` when the bytes come from a resident whose coverage this executor
/// does not re-establish. It only widens the claimed output rectangle; it
/// never changes a pixel.
///
/// Ordering is therefore load-bearing and observable: this reads `tmem`'s
/// post-image, so a `LoadBlock` staged before this call is visible and one
/// staged after is not.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn execute_texture_rectangle<'a, S: crate::TmemByteSource + Sync + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    draw: TexrectDraw,
    tile: TexrectTileBinding,
    tmem: &S,
    lut_mode: TextureLutMode,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    scissor: RdpScissorRect,
    resident_bytes: impl Into<Cow<'a, [u8]>>,
    already_initialized: Option<TargetRectangle>,
) -> Result<crate::targets::PrimitiveClip<CompletedColorTargetWrite>, TexrectExecutionError> {
    let mut owned = Some(resident_bytes.into().into_owned());
    execute_texture_rectangle_owned(
        candidate,
        other_mode,
        draw,
        TexrectTileBindings::single(tile),
        tmem,
        lut_mode,
        shading,
        blend_registers,
        Some(scissor),
        &mut owned,
        &mut None,
        already_initialized,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_texture_rectangle_owned<S: crate::TmemByteSource + Sync + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    draw: TexrectDraw,
    tiles: TexrectTileBindings,
    tmem: &S,
    lut_mode: TextureLutMode,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    scissor: Option<RdpScissorRect>,
    resident_bytes: &mut Option<Vec<u8>>,
    coverage: &mut Option<crate::targets::ColorCoverageState>,
    already_initialized: Option<TargetRectangle>,
) -> Result<crate::targets::PrimitiveClip<CompletedColorTargetWrite>, TexrectExecutionError> {
    execute_texture_rectangle_with_depth(
        candidate,
        other_mode,
        draw,
        tiles,
        tmem,
        lut_mode,
        shading,
        blend_registers,
        scissor,
        resident_bytes,
        coverage,
        already_initialized,
        None,
    )
}

/// Depth parameters for a strip-prepared `TextureRectangle`.
#[derive(Clone, Copy)]
pub(crate) struct PreparedRectDepthConfig {
    pub(crate) compare: bool,
    pub(crate) update: bool,
    pub(crate) mode: crate::state::DepthMode,
    pub(crate) source_is_primitive: bool,
    pub(crate) prim_depth: Option<crate::PrimDepth>,
}

/// One `TextureRectangle` validated and prepared for horizontal strip-parallel
/// execution across `band_pool`.
pub(crate) struct PreparedTexrectStrip<S: crate::TmemByteSource + Sync> {
    row_pixels: usize,
    row_bytes: usize,
    bytes_per_pixel: usize,
    clipped: super::geometry::ClippedTexrectExtent,
    draw: TexrectDraw,
    drawn: TargetRectangle,
    y_min: u32,
    y_max: u32,
    drawn_pixels: u64,
    sampling: TexrectSampling,
    rank_one: Option<RankOneCi4Rgba16>,
    prepared_sampler: Option<(PreparedTextureSampler, TmemFirstRowParity)>,
    prepared_sampler1: Option<(PreparedTextureSampler, TmemFirstRowParity)>,
    tmem: S,
    combiner: Option<TexrectCombiner>,
    copy_index8: bool,
    noise: Option<crate::targets::fragment::FragmentNoise>,
    prepared_terminal: PreparedFragmentTerminal,
    texel_convert: [Option<crate::state::CombinerConstantRegisters>; 2],
    aa_en: bool,
    im_rd: bool,
    depth_config: Option<PreparedRectDepthConfig>,
}

impl<S: crate::TmemByteSource + Sync> PreparedTexrectStrip<S> {
    #[inline]
    pub(crate) const fn drawn(&self) -> TargetRectangle {
        self.drawn
    }

    #[inline]
    pub(crate) const fn y_bounds(&self) -> (u32, u32) {
        (self.y_min, self.y_max)
    }

    #[inline]
    pub(crate) const fn drawn_pixels(&self) -> u64 {
        self.drawn_pixels
    }

    #[inline]
    pub(crate) const fn uses_depth(&self) -> bool {
        self.depth_config.is_some()
    }

    #[inline]
    pub(crate) const fn writes_depth(&self) -> bool {
        matches!(self.depth_config, Some(cfg) if cfg.update)
    }

    pub(crate) fn raster_strip(
        &self,
        strip_bytes: &mut [u8],
        strip_coverage: Option<&mut [u8]>,
        strip_depth: Option<crate::targets::DepthCells<'_>>,
        strip_y0: u32,
        strip_y1: u32,
    ) -> Result<(), TexrectExecutionError> {
        if self.y_max <= strip_y0 || self.y_min >= strip_y1 {
            return Ok(());
        }
        let overlap_y0 = self.y_min.max(strip_y0);
        let overlap_y1 = self.y_max.min(strip_y1);
        if overlap_y0 >= overlap_y1 {
            return Ok(());
        }
        let local_row0 = (overlap_y0 - strip_y0) as usize;
        let local_row1 = (overlap_y1 - strip_y0) as usize;
        let band_bytes = &mut strip_bytes[local_row0 * self.row_bytes..local_row1 * self.row_bytes];
        let band_coverage = strip_coverage
            .map(|cov| &mut cov[local_row0 * self.row_pixels..local_row1 * self.row_pixels]);
        let mut depth = self.depth_config.map(|cfg| {
            let cells = match (cfg.update, strip_depth) {
                (true, Some(crate::targets::DepthCells::ReadWrite(cells))) => {
                    crate::targets::DepthCells::ReadWrite(cells)
                }
                (false, Some(crate::targets::DepthCells::ReadWrite(cells))) => {
                    crate::targets::DepthCells::ReadOnly(cells)
                }
                (false, Some(crate::targets::DepthCells::ReadOnly(cells))) => {
                    crate::targets::DepthCells::ReadOnly(cells)
                }
                (true, Some(crate::targets::DepthCells::ReadOnly(_))) => {
                    unreachable!("segment bound ReadWrite depth whenever any draw updates Z")
                }
                (_, None) => unreachable!("segment depth slice bound for depth texrect"),
            };
            crate::targets::RectangleDepth {
                cells,
                compare: cfg.compare,
                mode: cfg.mode,
                source_is_primitive: cfg.source_is_primitive,
                prim_depth: cfg.prim_depth,
            }
        });
        raster_texrect_rows(
            band_bytes,
            band_coverage,
            depth.as_mut(),
            strip_y0,
            self.row_pixels,
            self.row_bytes,
            overlap_y0 - self.draw.top(),
            overlap_y1 - self.draw.top(),
            self.clipped,
            self.draw,
            self.bytes_per_pixel,
            self.sampling,
            self.rank_one,
            self.prepared_sampler,
            self.prepared_sampler1,
            &self.tmem,
            self.combiner,
            self.copy_index8,
            self.noise,
            self.prepared_terminal,
            self.texel_convert,
            self.aa_en,
            self.im_rd,
        )
    }
}

pub(crate) fn texrect_timing_census_enabled() -> bool {
    texrect_timing_census::enabled()
}

/// Validates and prepares one `TextureRectangle` for horizontal strip-parallel
/// execution without mutating the target buffers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_texrect_strip<S: crate::TmemByteSource + Sync>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    draw: TexrectDraw,
    tiles: TexrectTileBindings,
    tmem: S,
    lut_mode: TextureLutMode,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    scissor: Option<RdpScissorRect>,
    depth_config: Option<PreparedRectDepthConfig>,
) -> Result<crate::targets::PrimitiveClip<PreparedTexrectStrip<S>>, TexrectExecutionError> {
    let evaluation = admitted_cycle_evaluation(other_mode.cycle_type())?;
    let draw_noise = shading
        .with_noise_target_generation(candidate.generation().get())
        .draw_noise();
    let (base_inputs, tile_usage, noise) = match evaluation.validated_cycles() {
        Some(cycles) => {
            let validated = shading.validate_texrect_combiner_program(other_mode, cycles)?;
            (
                Some(validated.base_inputs()),
                validated.tile_usage(cycles),
                validated
                    .with_noise_target_generation(candidate.generation().get())
                    .fragment_noise(),
            )
        }
        None => (None, CombinerTileUsage::Tile0Only, None),
    };
    let (active, sampling, lod_fraction) = draw.active_tiles(tiles, tile_usage, other_mode, shading)?;
    let [active_tile0, active_tile1] = [active.tile0, active.tile1];
    for tile in [active_tile0, active_tile1].into_iter().flatten() {
        tile.count_power_on("rdp.tile_unset");
    }
    let blend_state = blend_registers.mode_state(other_mode);
    require_blendable_mode_for(
        blend_state,
        BlendShadeAlphaSource::RectangleZero,
    )?;
    let key = candidate.key();
    let format = key.format();
    let tile0_format =
        active_tile0.map(|tile| (tile.descriptor().format(), tile.descriptor().size()));
    let stages = TexrectFragmentStages::try_new_with_dither(
        other_mode,
        blend_registers.blend_color,
        Some(DitherSample::new(draw_noise, 0, 0)),
    )?
    .with_copy_source_format(format, other_mode.cycle_type(), tile0_format);
    let yuv_tile = |tile: Option<TexrectTileBinding>| {
        tile.is_some_and(|tile| tile.descriptor().format() == ImageFormat::Yuv)
    };
    let converts = [yuv_tile(active_tile0), yuv_tile(active_tile1)];
    let (texture_filter, texel_convert) = match evaluation {
        TexrectCombinerEvaluation::BlitsTheTexel => (TextureFilter::Point, [None; 2]),
        TexrectCombinerEvaluation::OneCycle | TexrectCombinerEvaluation::TwoCycle
            if converts == [false; 2] =>
        {
            (other_mode.texture_filter(), [None; 2])
        }
        TexrectCombinerEvaluation::OneCycle | TexrectCombinerEvaluation::TwoCycle => {
            match other_mode.texture_convert() {
                6 => (other_mode.texture_filter(), [None; 2]),
                mode @ (0 | 5) => {
                    let constants = shading.constants().unwrap_or_default();
                    if !constants.convert_written() {
                        fn64_diag::hit(fn64_diag::Kind::NeverWritten, "rdp.convert_unset");
                    }
                    let filter = if mode == 0 {
                        TextureFilter::Point
                    } else {
                        other_mode.texture_filter()
                    };
                    (filter, converts.map(|yuv| yuv.then_some(constants)))
                }
                mode => return Err(TexrectExecutionError::ReservedTextureConvert { mode }),
            }
        }
    };
    let rank_one = active_tile0
        .filter(|_| active_tile1.is_none() && texture_filter == TextureFilter::Point)
        .and_then(|tile| {
            RankOneCi4Rgba16::admit(shading.combine(), other_mode, format, lut_mode, tile, draw)
        });
    let prepared_sampler = match active_tile0 {
        Some(tile) if rank_one.is_none() => {
            let sampler = PreparedTextureSampler::try_new(
                tile.descriptor(),
                tile.size(),
                lut_mode,
                texture_filter,
            )
            .map_err(|source| TexrectExecutionError::Sample {
                column: 0,
                row: 0,
                source,
            })?;
            let parity = if tile.size().low_t().integer() & 1 == 1 {
                TmemFirstRowParity::Odd
            } else {
                TmemFirstRowParity::Even
            };
            Some((sampler, parity))
        }
        _ => None,
    };
    let prepared_sampler1 = match active_tile1 {
        Some(tile1) => {
            let sampler1 = PreparedTextureSampler::try_new(
                tile1.descriptor(),
                tile1.size(),
                lut_mode,
                texture_filter,
            )
            .map_err(|source| TexrectExecutionError::Sample {
                column: 0,
                row: 0,
                source,
            })?;
            let parity1 = if tile1.size().low_t().integer() & 1 == 1 {
                TmemFirstRowParity::Odd
            } else {
                TmemFirstRowParity::Even
            };
            Some((sampler1, parity1))
        }
        None => None,
    };
    let extent = key.extent();
    let crate::targets::PrimitiveClip::Visible(clipped) = clip_texrect_extent_for_cycle(
        draw,
        scissor,
        extent.width(),
        extent.height(),
        other_mode.cycle_type(),
    ) else {
        return Ok(crate::targets::PrimitiveClip::Empty);
    };
    let copy_index8 =
        key.format() == ColorTargetFormat::Index8 && evaluation.validated_cycles().is_none();
    note_visible_rectangle_blend(blend_state);
    let drawn = TargetRectangle::try_new(
        draw.left() + clipped.first_column,
        draw.top() + clipped.first_row,
        clipped.column_limit - clipped.first_column,
        clipped.row_limit - clipped.first_row,
    )?;
    let _plan = candidate.plan_rows(drawn)?;
    let bytes_per_pixel = format.bytes_per_pixel() as usize;
    let row_pixels = extent.width() as usize;
    let row_bytes = row_pixels * bytes_per_pixel;
    let drawn_pixels =
        u64::from(drawn.width()) * u64::from(drawn.height().div_ceil(clipped.row_step));
    let combiner = base_inputs.map(|mut base| match lod_fraction {
        TexrectLodFraction::Constant(fraction) => {
            base.lod_fraction = fraction;
            TexrectCombiner::Prepared(PreparedCombiner::new_with_texel1(
                shading.combine(),
                base,
                matches!(evaluation, TexrectCombinerEvaluation::TwoCycle),
                true,
                !tile_usage.needs_tile1(),
            ))
        }
        TexrectLodFraction::PerPixel(lod) => {
            TexrectCombiner::PerPixelLod(TexrectPerPixelLodCombiner {
                combine: shading.combine(),
                base,
                evaluation,
                lod,
                needs_tile1: tile_usage.needs_tile1(),
            })
        }
    });
    let prepared_terminal = PreparedFragmentTerminal::new(format, blend_state, stages);
    let y_min = draw.top() + clipped.first_row;
    let y_max = draw.top() + clipped.row_limit;
    Ok(crate::targets::PrimitiveClip::Visible(
        PreparedTexrectStrip {
            row_pixels,
            row_bytes,
            bytes_per_pixel,
            clipped,
            draw,
            drawn,
            y_min,
            y_max,
            drawn_pixels,
            sampling,
            rank_one,
            prepared_sampler,
            prepared_sampler1,
            tmem,
            combiner,
            copy_index8,
            noise,
            prepared_terminal,
            texel_convert,
            aa_en: other_mode.antialias_enabled(),
            im_rd: other_mode.image_read_enabled(),
            depth_config,
        },
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_texture_rectangle_with_depth<S: crate::TmemByteSource + Sync + ?Sized>(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    draw: TexrectDraw,
    tiles: TexrectTileBindings,
    tmem: &S,
    lut_mode: TextureLutMode,
    shading: TexrectShading,
    blend_registers: TexrectBlendRegisters,
    scissor: Option<RdpScissorRect>,
    resident_bytes: &mut Option<Vec<u8>>,
    coverage: &mut Option<crate::targets::ColorCoverageState>,
    already_initialized: Option<TargetRectangle>,
    mut depth: Option<crate::targets::RectangleDepth<'_>>,
) -> Result<crate::targets::PrimitiveClip<CompletedColorTargetWrite>, TexrectExecutionError> {
    let timing = texrect_timing_census::StartedDraw::if_enabled(
        shading.combine(),
        other_mode,
        candidate.key().format(),
        lut_mode,
        tiles.tile0,
        draw,
        u64::from(draw.width()) * u64::from(draw.height()),
    );
    // Copy cycle blits the texel to the destination with no combiner, which
    // is what the RDP itself does in that mode. One-cycle runs the texel
    // through the color combiner once per fragment; two-cycle runs it twice
    // with the cross-cycle carry, both through `crate::combiner`'s own
    // evaluators. Fill cycle samples no texture at all and is refused by
    // name rather than drawn as an approximation.
    let evaluation = admitted_cycle_evaluation(other_mode.cycle_type())?;
    // Selector admission runs before any pixel is produced, so an
    // unevaluatable program refuses with an untouched target rather than a
    // half-drawn one. Skipped in Copy cycle, where the RDP consults no
    // combiner program at all and gating on one would refuse a rectangle
    // the hardware draws.
    let draw_noise = shading
        .with_noise_target_generation(candidate.generation().get())
        .draw_noise();
    let (base_inputs, tile_usage, noise) = match evaluation.validated_cycles() {
        Some(cycles) => {
            let validated = shading.validate_texrect_combiner_program(other_mode, cycles)?;
            (
                Some(validated.base_inputs()),
                validated.tile_usage(cycles),
                validated
                    .with_noise_target_generation(candidate.generation().get())
                    .fragment_noise(),
            )
        }
        None => (None, CombinerTileUsage::Tile0Only, None),
    };
    let (active, sampling, lod_fraction) = draw.active_tiles(tiles, tile_usage, other_mode, shading)?;
    let [active_tile0, active_tile1] = [active.tile0, active.tile1];
    for tile in [active_tile0, active_tile1].into_iter().flatten() {
        tile.count_power_on("rdp.tile_unset");
    }
    // The blender's own admission, run at the same point and for the same
    // reason as the combiner's: before any pixel is produced, so a mode
    // this executor cannot evaluate exactly refuses with an untouched
    // target rather than a half-drawn one. Copy cycle passes through with
    // `cycle_count() == 0`, which is the RDP's own blender bypass.
    let blend_state = blend_registers.mode_state(other_mode);
    require_blendable_mode_for(
        blend_state,
        BlendShadeAlphaSource::RectangleZero,
    )?;
    // The other three post-combiner stages, admitted at the same point and
    // for the same reason: a mode this executor cannot evaluate exactly
    // refuses with an untouched target rather than a half-drawn one.
    let key = candidate.key();
    let format = key.format();
    let tile0_format =
        active_tile0.map(|tile| (tile.descriptor().format(), tile.descriptor().size()));
    let stages = TexrectFragmentStages::try_new_with_dither(
        other_mode,
        blend_registers.blend_color,
        Some(DitherSample::new(draw_noise, 0, 0)),
    )?
    .with_copy_source_format(format, other_mode.cycle_type(), tile0_format);
    // The texture filter converts YUV to RGB under `G_TC_CONV` (point sample,
    // then convert) and `G_TC_FILTCONV` (filter, then convert); `G_TC_FILT`
    // only filters (n64brew *Reality Display Processor/Commands*, Set Other
    // Modes `bi_lerp_0`/`bi_lerp_1`). Only a YUV tile converts here;
    // `fn64-render-reference` also converts non-YUV texels and RT64 ignores
    // the field, an open divergence (`docs/rt64/RT64-LANE-DIVERGENCES.md`
    // D11). Copy cycle bypasses the filter.
    let yuv_tile = |tile: Option<TexrectTileBinding>| {
        tile.is_some_and(|tile| tile.descriptor().format() == ImageFormat::Yuv)
    };
    let converts = [yuv_tile(active_tile0), yuv_tile(active_tile1)];
    let (texture_filter, texel_convert) = match evaluation {
        TexrectCombinerEvaluation::BlitsTheTexel => (TextureFilter::Point, [None; 2]),
        TexrectCombinerEvaluation::OneCycle | TexrectCombinerEvaluation::TwoCycle
            if converts == [false; 2] =>
        {
            (other_mode.texture_filter(), [None; 2])
        }
        TexrectCombinerEvaluation::OneCycle | TexrectCombinerEvaluation::TwoCycle => {
            match other_mode.texture_convert() {
                6 => (other_mode.texture_filter(), [None; 2]),
                mode @ (0 | 5) => {
                    let constants = shading.constants().unwrap_or_default();
                    if !constants.convert_written() {
                        fn64_diag::hit(fn64_diag::Kind::NeverWritten, "rdp.convert_unset");
                    }
                    let filter = if mode == 0 {
                        TextureFilter::Point
                    } else {
                        other_mode.texture_filter()
                    };
                    (filter, converts.map(|yuv| yuv.then_some(constants)))
                }
                mode => return Err(TexrectExecutionError::ReservedTextureConvert { mode }),
            }
        }
    };
    // Rank one specializes single-tile sampling. Both samplers use the same fragment terminal.
    let rank_one = active_tile0
        .filter(|_| active_tile1.is_none() && texture_filter == TextureFilter::Point)
        .and_then(|tile| {
            RankOneCi4Rgba16::admit(shading.combine(), other_mode, format, lut_mode, tile, draw)
        });
    let prepared_sampler = match active_tile0 {
        Some(tile) if rank_one.is_none() => {
            let sampler = PreparedTextureSampler::try_new(
                tile.descriptor(),
                tile.size(),
                lut_mode,
                texture_filter,
            )
            .map_err(|source| TexrectExecutionError::Sample {
                column: 0,
                row: 0,
                source,
            })?;
            // First-row parity must match the TMEM writer's `LoadTile` XOR4 bank-exchange
            // rule (`tmem/types.rs`: `(low_t.integer() + row) & 1` vs `tmem/read.rs`:
            // `first_is_odd ^ (row & 1)`). A frozen `Even` inverts every row when `low_t`
            // is odd and causes edge pixels to read unwritten TMEM bytes.
            let parity = if tile.size().low_t().integer() & 1 == 1 {
                TmemFirstRowParity::Odd
            } else {
                TmemFirstRowParity::Even
            };
            Some((sampler, parity))
        }
        _ => None,
    };
    let prepared_sampler1 = match active_tile1 {
        Some(tile1) => {
            let sampler1 = PreparedTextureSampler::try_new(
                tile1.descriptor(),
                tile1.size(),
                lut_mode,
                texture_filter,
            )
            .map_err(|source| TexrectExecutionError::Sample {
                column: 0,
                row: 0,
                source,
            })?;
            let parity1 = if tile1.size().low_t().integer() & 1 == 1 {
                TmemFirstRowParity::Odd
            } else {
                TmemFirstRowParity::Even
            };
            Some((sampler1, parity1))
        }
        None => None,
    };
    let extent = key.extent();
    let crate::targets::PrimitiveClip::Visible(clipped) = clip_texrect_extent_for_cycle(
        draw,
        scissor,
        extent.width(),
        extent.height(),
        other_mode.cycle_type(),
    ) else {
        // Valid 0-pixel hardware draw (scissored away): leave resident_bytes
        // untouched so the caller retains ownership without cloning.
        return Ok(crate::targets::PrimitiveClip::Empty);
    };
    let copy_index8 =
        key.format() == ColorTargetFormat::Index8 && evaluation.validated_cycles().is_none();
    note_visible_rectangle_blend(blend_state);
    let mut bytes = resident_bytes.take().ok_or_else(|| {
        if candidate.predecessor().is_some() {
            TexrectExecutionError::MissingResidentBytes { key }
        } else {
            TexrectExecutionError::MissingSeedBytes { key }
        }
    })?;
    // The claim bounds the seeded result. The journal and the raster walk
    // use the field stride within it, leaving intervening rows untouched.
    let drawn = TargetRectangle::try_new(
        draw.left() + clipped.first_column,
        draw.top() + clipped.first_row,
        clipped.column_limit - clipped.first_column,
        clipped.row_limit - clipped.first_row,
    )?;
    let _plan = candidate.plan_rows(drawn)?;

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
    let mut coverage_state =
        crate::targets::ColorCoverageState::for_draw(coverage.take(), key, &bytes);
    // Keep the offsets relative to the original rectangle so scissoring
    // preserves the sampled texel at each surviving pixel (ClippedTexrectExtent).
    let row_pixels = extent.width() as usize;
    let row_bytes = row_pixels * bytes_per_pixel;
    let first_screen_row = (draw.top() + clipped.first_row) as usize;
    let row_count = (clipped.row_limit - clipped.first_row) as usize;
    let drawn_pixels = u64::from(drawn.width()) * u64::from(drawn.height().div_ceil(clipped.row_step));
    let screen_slice =
        &mut bytes[first_screen_row * row_bytes..(first_screen_row + row_count) * row_bytes];
    let screen_coverage = &mut coverage_state.cells_mut()
        [first_screen_row * row_pixels..(first_screen_row + row_count) * row_pixels];

    let combiner = base_inputs.map(|mut base| match lod_fraction {
        TexrectLodFraction::Constant(fraction) => {
            base.lod_fraction = fraction;
            TexrectCombiner::Prepared(PreparedCombiner::new_with_texel1(
                shading.combine(),
                base,
                matches!(evaluation, TexrectCombinerEvaluation::TwoCycle),
                true,
                !tile_usage.needs_tile1(),
            ))
        }
        TexrectLodFraction::PerPixel(lod) => {
            TexrectCombiner::PerPixelLod(TexrectPerPixelLodCombiner {
                combine: shading.combine(),
                base,
                evaluation,
                lod,
                needs_tile1: tile_usage.needs_tile1(),
            })
        }
    });
    let prepared_terminal = PreparedFragmentTerminal::new(format, blend_state, stages);

    const MIN_PARALLEL_TEXRECT_PIXELS: u64 = 1_536;
    const MIN_PARALLEL_TEXRECT_ROWS: usize = 8;
    let use_parallel = depth.is_none()
        && crate::targets::raw_triangle::parallel_raster_enabled()
        && drawn_pixels >= MIN_PARALLEL_TEXRECT_PIXELS
        && row_count >= MIN_PARALLEL_TEXRECT_ROWS;
    let aa_en = other_mode.antialias_enabled();
    let im_rd = other_mode.image_read_enabled();

    if use_parallel {
        let workers = crate::targets::raw_triangle::band_pool::BAND_THREADS + 1;
        let band_rows = row_count.div_ceil(workers).max(1);
        let bands = screen_slice
            .chunks_mut(band_rows * row_bytes)
            .zip(screen_coverage.chunks_mut(band_rows * row_pixels))
            .enumerate()
            .map(|(band_index, (band_bytes, band_cov))| {
                let row_offset = (band_index * band_rows) as u32;
                let band_first_row = clipped.first_row + row_offset;
                let band_row_count = (band_bytes.len() / row_bytes) as u32;
                (
                    band_first_row,
                    band_first_row + band_row_count,
                    band_bytes,
                    band_cov,
                )
            });
        crate::targets::raw_triangle::band_pool::drain(
            bands,
            |(band_first_row, band_row_limit, band_bytes, band_cov)| {
                raster_texrect_rows(
                    band_bytes,
                    Some(band_cov),
                    None,
                    0,
                    row_pixels,
                    row_bytes,
                    band_first_row,
                    band_row_limit,
                    clipped,
                    draw,
                    bytes_per_pixel,
                    sampling,
                    rank_one,
                    prepared_sampler,
                    prepared_sampler1,
                    tmem,
                    combiner,
                    copy_index8,
                    noise,
                    prepared_terminal,
                    texel_convert,
                    aa_en,
                    im_rd,
                )
            },
        )?;
    } else {
        raster_texrect_rows(
            screen_slice,
            Some(screen_coverage),
            depth.as_mut(),
            0,
            row_pixels,
            row_bytes,
            clipped.first_row,
            clipped.row_limit,
            clipped,
            draw,
            bytes_per_pixel,
            sampling,
            rank_one,
            prepared_sampler,
            prepared_sampler1,
            tmem,
            combiner,
            copy_index8,
            noise,
            prepared_terminal,
            texel_convert,
            aa_en,
            im_rd,
        )?;
    }

    let device_bytes = DeviceColorBytes::new_for_fill(key, candidate.generation(), format, bytes)?;
    // The claimed rectangle is the union of what this texrect covered and
    // what `already_initialized` says the incoming `resident_bytes` already
    // proved -- not the texrect's own rectangle alone.
    //
    // `admit_completed_initialization` reads this rectangle to decide
    // whether a brand-new target is fully initialized, and it is right to:
    // every byte of a new target must come from a proven write. In the
    // composed fill+texrect shape those bytes DO all come from proven
    // writes, just from two of them -- the fill initialized the whole
    // extent and this executor patched a sub-rectangle of that same buffer.
    // Reporting only the sub-rectangle would understate what the buffer
    // proves and be rejected; reporting the full extent unconditionally
    // would overstate it for a texrect with no fill under it. The union is
    // the honest answer, and the caller supplies the other half rather than
    // this executor assuming one.
    //
    // `drawn`, not `rectangle`: the claim must be what this call actually
    // wrote. A clipped texrect covers less than its command asked for, and
    // claiming the unclipped rect would assert proof over pixels the
    // scissor kept it away from.
    let claimed = union_rectangle(drawn, already_initialized);
    let completed = CompletedColorTargetWrite::new_for_fill(
        key,
        candidate.generation(),
        key.range(),
        claimed,
        device_bytes,
        Some(coverage_state),
    );
    if let Some(timing) = timing {
        timing.finish(drawn_pixels);
    }
    Ok(crate::targets::PrimitiveClip::Visible(completed))
}

type BoundSampler<'a, S> = (crate::tmem::BoundPreparedTextureSampler<'a, S>, TmemFirstRowParity);

impl TexrectSampling {
    #[inline]
    pub(in crate::targets) fn sample_pair<S: crate::TmemByteSource + ?Sized>(
        self,
        draw: TexrectDraw,
        column: u32,
        row: u32,
        [base, next]: [Option<&mut BoundSampler<'_, S>>; 2],
        copy_index8: bool,
        convert: [Option<crate::state::CombinerConstantRegisters>; 2],
    ) -> Result<([u8; 4], [u8; 4]), TexrectExecutionError> {
        let st = draw.coordinates_at(column, row);
        let coordinates = PointSampleCoordinates::new(
            TextureCoordinateS10_5::from_raw(st.0),
            TextureCoordinateS10_5::from_raw(st.1),
        );
        let sample = |binding: Option<&mut BoundSampler<'_, S>>, index: usize| {
            let Some((sampler, parity)) = binding else {
                return Ok([0; 4]);
            };
            let request = PointSampleRequest::new(coordinates, *parity);
            let texel = if copy_index8 {
                sampler.sample_copy_index8(request)
            } else {
                sampler.sample(request)
            }
            .map_err(|source| TexrectExecutionError::Sample { column, row, source })?;
            Ok::<_, TexrectExecutionError>(match convert[index] {
                Some(registers) => registers.convert_texel(texel),
                None => texel,
            })
        };
        if let Self::VariableDetail { lod, usage } = self {
            if draw.lod_selection_at(lod, column, row, st).0[0] == 1 {
                let texel = sample(next, 1)?;
                return Ok((texel, texel));
            }
            if !usage.needs_tile1() {
                return Ok((sample(base, 0)?, [0; 4]));
            }
        }
        Ok((sample(base, 0)?, sample(next, 1)?))
    }

    #[inline]
    pub(in crate::targets) fn sample_pair_with_lod<S: crate::TmemByteSource + ?Sized>(
        self,
        draw: TexrectDraw,
        column: u32,
        row: u32,
        [base, next]: [Option<&mut BoundSampler<'_, S>>; 2],
        copy_index8: bool,
        convert: [Option<crate::state::CombinerConstantRegisters>; 2],
        lod_for_fraction: TexrectLod,
    ) -> Result<([u8; 4], [u8; 4], f32), TexrectExecutionError> {
        let st = draw.coordinates_at(column, row);
        let (offsets, frac) = draw.lod_selection_at(lod_for_fraction, column, row, st);
        let lod_fraction = frac.combiner_input();
        if base.is_none() && next.is_none() {
            return Ok(([0; 4], [0; 4], lod_fraction));
        }
        let coordinates = PointSampleCoordinates::new(
            TextureCoordinateS10_5::from_raw(st.0),
            TextureCoordinateS10_5::from_raw(st.1),
        );
        let sample = |binding: Option<&mut BoundSampler<'_, S>>, index: usize| {
            let Some((sampler, parity)) = binding else {
                return Ok([0; 4]);
            };
            let request = PointSampleRequest::new(coordinates, *parity);
            let texel = if copy_index8 {
                sampler.sample_copy_index8(request)
            } else {
                sampler.sample(request)
            }
            .map_err(|source| TexrectExecutionError::Sample { column, row, source })?;
            Ok::<_, TexrectExecutionError>(match convert[index] {
                Some(registers) => registers.convert_texel(texel),
                None => texel,
            })
        };
        if let Self::VariableDetail { usage, .. } = self {
            if offsets[0] == 1 {
                let texel = sample(next, 1)?;
                return Ok((texel, texel, lod_fraction));
            }
            if !usage.needs_tile1() {
                return Ok((sample(base, 0)?, [0; 4], lod_fraction));
            }
        }
        Ok((sample(base, 0)?, sample(next, 1)?, lod_fraction))
    }
}

#[allow(clippy::too_many_arguments)]
fn raster_texrect_rows<S: crate::TmemByteSource + Sync + ?Sized>(
    band_bytes: &mut [u8],
    mut band_coverage: Option<&mut [u8]>,
    mut depth: Option<&mut crate::targets::RectangleDepth<'_>>,
    depth_base_y: u32,
    row_pixels: usize,
    row_bytes: usize,
    first_row: u32,
    row_limit: u32,
    clipped: super::geometry::ClippedTexrectExtent,
    draw: TexrectDraw,
    bytes_per_pixel: usize,
    sampling: TexrectSampling,
    rank_one: Option<RankOneCi4Rgba16>,
    prepared_sampler: Option<(PreparedTextureSampler, TmemFirstRowParity)>,
    prepared_sampler1: Option<(PreparedTextureSampler, TmemFirstRowParity)>,
    tmem: &S,
    combiner: Option<TexrectCombiner>,
    copy_index8: bool,
    noise: Option<crate::targets::fragment::FragmentNoise>,
    prepared_terminal: PreparedFragmentTerminal,
    texel_convert: [Option<crate::state::CombinerConstantRegisters>; 2],
    aa_en: bool,
    im_rd: bool,
) -> Result<(), TexrectExecutionError> {
    let mut bound_sampler =
        prepared_sampler.map(|(sampler, parity)| (sampler.bind(tmem), parity));
    let mut bound_sampler1 =
        prepared_sampler1.map(|(sampler, parity)| (sampler.bind(tmem), parity));
    let samples_any_tile = bound_sampler.is_some() || bound_sampler1.is_some();
    let fast_combiner = match combiner {
        None => Some(None),
        Some(TexrectCombiner::Prepared(prepared)) => Some(Some(prepared)),
        Some(TexrectCombiner::PerPixelLod(_)) => None,
    };
    let fast_single_tile = samples_any_tile
        && !draw.flipped_axes
        && sampling == TexrectSampling::Fixed
        && !copy_index8
        && rank_one.is_none()
        && bound_sampler.is_some()
        && bound_sampler1.is_none()
        && texel_convert[0].is_none()
        && fast_combiner.is_some();
    let wire_s_step = draw.wire_gradients.map(|(dsdx, _, copy_mode)| {
        let shift = if copy_mode { 7u32 } else { 5u32 };
        (
            i64::from(draw.s_start),
            i64::from(dsdx),
            i64::from(dsdx) * i64::from(clipped.first_column + draw.origin_offset_x),
            shift,
        )
    });
    // Each band starts at an arbitrary physical row. Align it to the
    // clipped field without rebasing the texture's T ramp or the byte slice.
    debug_assert!(matches!(clipped.row_step, 1 | 2));
    let skip = (first_row - clipped.first_row) % clipped.row_step;
    for row in (first_row + skip..row_limit).step_by(clipped.row_step as usize) {
        let band_row_idx = (row - first_row) as usize;
        let row_slice = &mut band_bytes[band_row_idx * row_bytes..(band_row_idx + 1) * row_bytes];
        let mut row_cov = band_coverage
            .as_deref_mut()
            .map(|cov| &mut cov[band_row_idx * row_pixels..(band_row_idx + 1) * row_pixels]);
        let screen_y = draw.top() + row;
        if let Some(prepared_combiner) = fast_combiner.filter(|_| fast_single_tile) {
            let (sampler, parity) = bound_sampler
                .as_mut()
                .expect("fast_single_tile guarantees bound_sampler is Some");
            let row_t = sampler.resolve_row_t(TextureCoordinateS10_5::from_raw(draw.t_at(row)));
            let mut s_acc = wire_s_step.map_or(0, |(_, _, init, _)| init);
            for column in clipped.first_column..clipped.column_limit {
                let s_raw = match wire_s_step {
                    Some((s_start, dsdx, _, shift)) => {
                        let s = (s_start + (s_acc >> shift)) as i16;
                        s_acc += dsdx;
                        s
                    }
                    None => draw.s_at(column),
                };
                let sampled_rgba = sampler
                    .sample_with_resolved_t(TextureCoordinateS10_5::from_raw(s_raw), row_t, *parity)
                    .map_err(|source| TexrectExecutionError::Sample {
                        column,
                        row,
                        source,
                    })?;
                let screen_x = draw.left() + column;
                let rgba = match prepared_combiner {
                    None => sampled_rgba,
                    Some(combiner) => combiner.combine_rgba8_pair_with_noise(
                        sampled_rgba,
                        [0; 4],
                        [0.0; 4],
                        noise.map_or(0.0, |noise| noise.unit(screen_x, screen_y)),
                    ),
                };
                let pixel_x = screen_x as usize;
                let offset = pixel_x * bytes_per_pixel;
                let global_pixel = (screen_y - depth_base_y) as usize * row_pixels + pixel_x;
                if let Some(cov_row) = row_cov.as_deref_mut() {
                    let mem_cov = Coverage::new(cov_row[pixel_x]);
                    let eff_cov = prepared_terminal.pixel_coverage(Coverage::FULL, rgba[3]);
                    if prepared_combiner.is_some() && aa_en && eff_cov.count() == 0 {
                        continue;
                    }
                    if let Some(d) = depth.as_deref() {
                        if !d.passes(global_pixel, eff_cov, mem_cov, im_rd) {
                            continue;
                        }
                    }
                    let outcome = prepared_terminal.execute_with_pixel_coverage(
                        &mut row_slice[offset..offset + bytes_per_pixel],
                        rgba,
                        screen_x,
                        screen_y,
                        eff_cov,
                        mem_cov,
                        0,
                    )?;
                    cov_row[pixel_x] = outcome.destination.count();
                    if outcome.commit_depth {
                        if let Some(d) = depth.as_deref_mut() {
                            d.commit(global_pixel);
                        }
                    }
                } else {
                    let eff_cov = prepared_terminal.pixel_coverage(Coverage::FULL, rgba[3]);
                    if prepared_combiner.is_some() && aa_en && eff_cov.count() == 0 {
                        continue;
                    }
                    if let Some(d) = depth.as_deref() {
                        if !d.passes(global_pixel, eff_cov, Coverage::FULL, im_rd) {
                            continue;
                        }
                    }
                    let committed = prepared_terminal.execute_without_coverage_with_shade_alpha(
                        &mut row_slice[offset..offset + bytes_per_pixel],
                        rgba,
                        screen_x,
                        screen_y,
                        0,
                    )?;
                    if committed {
                        if let Some(d) = depth.as_deref_mut() {
                            d.commit(global_pixel);
                        }
                    }
                }
            }
            continue;
        }
        for column in clipped.first_column..clipped.column_limit {
            let screen_x = draw.left() + column;
            let rgba = match combiner {
                Some(TexrectCombiner::PerPixelLod(per_pixel)) => {
                    let (sampled_rgba, sampled_rgba1, lod_frac) = sampling.sample_pair_with_lod(
                        draw,
                        column,
                        row,
                        [bound_sampler.as_mut(), bound_sampler1.as_mut()],
                        copy_index8,
                        texel_convert,
                        per_pixel.lod,
                    )?;
                    per_pixel.combine_rgba8(
                        sampled_rgba,
                        sampled_rgba1,
                        lod_frac,
                        noise.map_or(0.0, |noise| noise.unit(screen_x, screen_y)),
                    )
                }
                combiner => {
                    let (sampled_rgba, sampled_rgba1) = if let Some(specialized) = rank_one {
                        let (s, t) = draw.coordinates_at(column, row);
                        (specialized.sample(tmem, s, t), [0; 4])
                    } else if samples_any_tile {
                        sampling.sample_pair(
                            draw,
                            column,
                            row,
                            [bound_sampler.as_mut(), bound_sampler1.as_mut()],
                            copy_index8,
                            texel_convert,
                        )?
                    } else {
                        ([0; 4], [0; 4])
                    };
                    match combiner {
                        None => sampled_rgba,
                        Some(TexrectCombiner::Prepared(prepared)) => prepared
                            .combine_rgba8_pair_with_noise(
                                sampled_rgba,
                                sampled_rgba1,
                                [0.0; 4],
                                noise.map_or(0.0, |noise| noise.unit(screen_x, screen_y)),
                            ),
                        Some(TexrectCombiner::PerPixelLod(_)) => unreachable!(),
                    }
                }
            };
            let pixel_x = screen_x as usize;
            let offset = pixel_x * bytes_per_pixel;
            let global_pixel = (screen_y - depth_base_y) as usize * row_pixels + pixel_x;
            if let Some(cov_row) = row_cov.as_deref_mut() {
                let mem_cov = Coverage::new(cov_row[pixel_x]);
                let eff_cov = prepared_terminal.pixel_coverage(Coverage::FULL, rgba[3]);
                if combiner.is_some() && aa_en && eff_cov.count() == 0 {
                    continue;
                }
                if let Some(d) = depth.as_deref() {
                    if !d.passes(global_pixel, eff_cov, mem_cov, im_rd) {
                        continue;
                    }
                }
                let outcome = prepared_terminal.execute_with_pixel_coverage(
                    &mut row_slice[offset..offset + bytes_per_pixel],
                    rgba,
                    screen_x,
                    screen_y,
                    eff_cov,
                    mem_cov,
                    0,
                )?;
                cov_row[pixel_x] = outcome.destination.count();
                if outcome.commit_depth {
                    if let Some(d) = depth.as_deref_mut() {
                        d.commit(global_pixel);
                    }
                }
            } else {
                let eff_cov = prepared_terminal.pixel_coverage(Coverage::FULL, rgba[3]);
                if combiner.is_some() && aa_en && eff_cov.count() == 0 {
                    continue;
                }
                if let Some(d) = depth.as_deref() {
                    if !d.passes(global_pixel, eff_cov, Coverage::FULL, im_rd) {
                        continue;
                    }
                }
                let committed = prepared_terminal.execute_without_coverage_with_shade_alpha(
                    &mut row_slice[offset..offset + bytes_per_pixel],
                    rgba,
                    screen_x,
                    screen_y,
                    0,
                )?;
                if committed {
                    if let Some(d) = depth.as_deref_mut() {
                        d.commit(global_pixel);
                    }
                }
            }
        }
    }
    Ok(())
}

/// The smallest rectangle containing both, or `covered` alone when there is
/// no prior proven region.
fn union_rectangle(
    covered: TargetRectangle,
    already_initialized: Option<TargetRectangle>,
) -> TargetRectangle {
    let Some(prior) = already_initialized else {
        return covered;
    };
    let x = covered.x().min(prior.x());
    let y = covered.y().min(prior.y());
    let right = (covered.x() + covered.width()).max(prior.x() + prior.width());
    let bottom = (covered.y() + covered.height()).max(prior.y() + prior.height());
    TargetRectangle::try_new(x, y, right - x, bottom - y)
        .expect("a union of two in-bounds rectangles is in bounds")
}

/// Default-off timing for successful CPU texrect execution, keyed by every
/// state field needed to choose a closed exact specialization.
///
/// There is deliberately no task identifier here: the target executor owns
/// no production scheduling context. Rows are cumulative rankings. Joining a
/// row to one drawn-frame tail requires the production caller to supply its
/// task/member identity at the `execute_scheduled_texrect` seam rather than
/// introducing an ambient thread-local identity in this reusable executor.
mod texrect_timing_census {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const REPORT_EVERY_CALLS: u64 = 5_000;

    const fn target_format_code(format: ColorTargetFormat) -> u8 {
        match format {
            ColorTargetFormat::Index8 => 8,
            ColorTargetFormat::Rgba16 => 16,
            ColorTargetFormat::Rgba32 => 32,
        }
    }

    /// Public RDP `G_TT_*` encodings: disabled=0, RGBA16=2, IA16=3.
    const fn lut_mode_code(mode: TextureLutMode) -> u8 {
        match mode {
            TextureLutMode::Disabled => 0,
            TextureLutMode::Rgba16 => 2,
            TextureLutMode::Ia16 => 3,
        }
    }

    /// Public RDP image-format encodings (`G_IM_FMT_*`).
    const fn tile_format_code(format: ImageFormat) -> u8 {
        match format {
            ImageFormat::Rgba => 0,
            ImageFormat::Yuv => 1,
            ImageFormat::ColorIndex => 2,
            ImageFormat::IntensityAlpha => 3,
            ImageFormat::Intensity => 4,
            ImageFormat::Reserved(format) => format.wire_code(),
        }
    }

    const fn tile_size_bits(size: PixelSize) -> u8 {
        match size {
            PixelSize::Bits4 => 4,
            PixelSize::Bits8 => 8,
            PixelSize::Bits16 => 16,
            PixelSize::Bits32 => 32,
        }
    }

    const fn address_mode_bits(mode: TileAddressMode) -> u8 {
        let mirror = if mode.mirror() { 1 } else { 0 };
        let clamp = if mode.clamp() { 1 } else { 0 };
        mirror | (clamp << 1)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct Key {
        combine_low: u32,
        combine_high: u32,
        other_mode_high: u32,
        other_mode_low: u32,
        target_format: u8,
        lut_mode: u8,
        tile_format: u8,
        tile_size: u8,
        tile_line_words: u16,
        tile_tmem_word: u16,
        tile_palette: u8,
        tile_s_mode: u8,
        tile_mask_s: u8,
        tile_shift_s: u8,
        tile_t_mode: u8,
        tile_mask_t: u8,
        tile_shift_t: u8,
        tile_low_s: u16,
        tile_low_t: u16,
        tile_high_s: u16,
        tile_high_t: u16,
        tile_low_t_parity: u8,
        flipped_axes: bool,
    }

    impl Key {
        fn new(
            combine: CombineParams,
            other_mode: OtherMode,
            target_format: ColorTargetFormat,
            lut_mode: TextureLutMode,
            tile: Option<TexrectTileBinding>,
            draw: TexrectDraw,
        ) -> Self {
            match tile {
                Some(tile) => {
                    let descriptor = tile.descriptor();
                    let size = tile.size();
                    Self {
                        combine_low: combine.low(),
                        combine_high: combine.high(),
                        other_mode_high: other_mode.high(),
                        other_mode_low: other_mode.low(),
                        target_format: target_format_code(target_format),
                        lut_mode: lut_mode_code(lut_mode),
                        tile_format: tile_format_code(descriptor.format()),
                        tile_size: tile_size_bits(descriptor.size()),
                        tile_line_words: descriptor.line_words(),
                        tile_tmem_word: descriptor.tmem().get(),
                        tile_palette: descriptor.palette(),
                        tile_s_mode: address_mode_bits(descriptor.s_mode()),
                        tile_mask_s: descriptor.mask_s(),
                        tile_shift_s: descriptor.shift_s(),
                        tile_t_mode: address_mode_bits(descriptor.t_mode()),
                        tile_mask_t: descriptor.mask_t(),
                        tile_shift_t: descriptor.shift_t(),
                        tile_low_s: size.low_s().raw(),
                        tile_low_t: size.low_t().raw(),
                        tile_high_s: size.high_s().raw(),
                        tile_high_t: size.high_t().raw(),
                        tile_low_t_parity: (size.low_t().integer() & 1) as u8,
                        flipped_axes: draw.flipped_axes,
                    }
                }
                None => Self {
                    combine_low: combine.low(),
                    combine_high: combine.high(),
                    other_mode_high: other_mode.high(),
                    other_mode_low: other_mode.low(),
                    target_format: target_format_code(target_format),
                    lut_mode: lut_mode_code(lut_mode),
                    tile_format: u8::MAX,
                    tile_size: 0,
                    tile_line_words: 0,
                    tile_tmem_word: 0,
                    tile_palette: 0,
                    tile_s_mode: 0,
                    tile_mask_s: 0,
                    tile_shift_s: 0,
                    tile_t_mode: 0,
                    tile_mask_t: 0,
                    tile_shift_t: 0,
                    tile_low_s: 0,
                    tile_low_t: 0,
                    tile_high_s: 0,
                    tile_high_t: 0,
                    tile_low_t_parity: 0,
                    flipped_axes: draw.flipped_axes,
                },
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct Stats {
        calls: u64,
        requested_pixels: u64,
        clipped_pixels: u64,
        elapsed_ns: u128,
        max_call_ns: u128,
    }

    impl Stats {
        fn note(&mut self, requested_pixels: u64, clipped_pixels: u64, elapsed: Duration) {
            self.calls += 1;
            self.requested_pixels += requested_pixels;
            self.clipped_pixels += clipped_pixels;
            self.elapsed_ns += elapsed.as_nanos();
            self.max_call_ns = self.max_call_ns.max(elapsed.as_nanos());
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct Census {
        calls: u64,
        keys: BTreeMap<Key, Stats>,
    }

    static CENSUS: Mutex<Option<Census>> = Mutex::new(None);
    static LAST_EMITTED_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    struct ThreadExitReporter;

    impl Drop for ThreadExitReporter {
        fn drop(&mut self) {
            flush("final");
        }
    }

    thread_local! {
        static THREAD_EXIT_REPORTER: ThreadExitReporter = const { ThreadExitReporter };
    }

    /// Takes `Option<&str>` since task 2.2b (was `Option<&OsStr>`): the
    /// crate's single permitted read site returns `Option<String>`. "Set to
    /// anything but `0`" is the same predicate either way.
    fn env_value_enables(value: Option<&str>) -> bool {
        value.is_some_and(|value| value != "0")
    }

    pub(super) fn enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let enabled = *ENABLED.get_or_init(|| {
            env_value_enables(crate::diag_env::diag_env("FN64_TEXRECT_TIMING_CENSUS").as_deref())
        });
        if enabled {
            THREAD_EXIT_REPORTER.with(|_| {});
        }
        enabled
    }

    pub(super) struct StartedDraw {
        key: Key,
        requested_pixels: u64,
        started: Instant,
    }

    impl StartedDraw {
        pub(super) fn if_enabled(
            combine: CombineParams,
            other_mode: OtherMode,
            target_format: ColorTargetFormat,
            lut_mode: TextureLutMode,
            tile: Option<TexrectTileBinding>,
            draw: TexrectDraw,
            requested_pixels: u64,
        ) -> Option<Self> {
            enabled().then(|| Self {
                key: Key::new(combine, other_mode, target_format, lut_mode, tile, draw),
                requested_pixels,
                started: Instant::now(),
            })
        }

        pub(super) fn finish(self, clipped_pixels: u64) {
            note(
                self.key,
                self.requested_pixels,
                clipped_pixels,
                self.started.elapsed(),
            );
        }
    }

    fn note(key: Key, requested_pixels: u64, clipped_pixels: u64, elapsed: Duration) {
        let snapshot = {
            let mut guard = CENSUS.lock().expect("texrect timing census mutex poisoned");
            let census = guard.get_or_insert_with(Census::default);
            census.calls += 1;
            census
                .keys
                .entry(key)
                .or_default()
                .note(requested_pixels, clipped_pixels, elapsed);
            (census.calls % REPORT_EVERY_CALLS == 0).then(|| census.clone())
        };
        if let Some(snapshot) = snapshot {
            emit_snapshot("periodic", &snapshot);
        }
    }

    pub(super) fn flush(tag: &str) {
        let snapshot = CENSUS
            .lock()
            .expect("texrect timing census mutex poisoned")
            .as_ref()
            .cloned();
        if let Some(snapshot) = snapshot {
            emit_snapshot(tag, &snapshot);
        }
    }

    fn emit_snapshot(tag: &str, census: &Census) {
        use std::sync::atomic::Ordering;

        let prior = LAST_EMITTED_CALLS.fetch_max(census.calls, Ordering::Relaxed);
        if census.calls <= prior {
            return;
        }
        for row in format_report(tag, census) {
            eprintln!("{row}");
        }
    }

    fn format_report(tag: &str, census: &Census) -> Vec<String> {
        let mut ranked = census.keys.iter().collect::<Vec<_>>();
        ranked.sort_by(|(key_a, stats_a), (key_b, stats_b)| {
            stats_b
                .elapsed_ns
                .cmp(&stats_a.elapsed_ns)
                .then_with(|| key_a.cmp(key_b))
        });
        let total_requested = census
            .keys
            .values()
            .map(|stats| stats.requested_pixels)
            .sum::<u64>();
        let total_clipped = census
            .keys
            .values()
            .map(|stats| stats.clipped_pixels)
            .sum::<u64>();
        let total_ns = census
            .keys
            .values()
            .map(|stats| stats.elapsed_ns)
            .sum::<u128>();
        let mut rows = vec![format!(
            "[fn64-texrect-census] snapshot={tag} calls={} keys={} requested_pixels={} clipped_pixels={} elapsed_ns={} elapsed_ms={:.3}",
            census.calls,
            census.keys.len(),
            total_requested,
            total_clipped,
            total_ns,
            total_ns as f64 / 1_000_000.0,
        )];
        for (rank, (key, stats)) in ranked.into_iter().take(16).enumerate() {
            rows.push(format_row(tag, rank + 1, key, stats));
        }
        rows
    }

    fn format_row(tag: &str, rank: usize, key: &Key, stats: &Stats) -> String {
        let ns_per_clipped_pixel = if stats.clipped_pixels == 0 {
            0.0
        } else {
            stats.elapsed_ns as f64 / stats.clipped_pixels as f64
        };
        format!(
            "[fn64-texrect-census] snapshot={tag} rank={rank} combine={:#010x}/{:#010x} other={:#010x}/{:#010x} target_fmt={} lut={} tile_fmt={} tile_size={} line_words={} tmem_word={} palette={} s_mode={} mask_s={} shift_s={} t_mode={} mask_t={} shift_t={} low_s={} low_t={} high_s={} high_t={} low_t_parity={} flipped={} calls={} requested_pixels={} clipped_pixels={} elapsed_ns={} max_call_ns={} elapsed_ms={:.3} max_call_ms={:.3} ns_per_clipped_pixel={:.2}",
            key.combine_low,
            key.combine_high,
            key.other_mode_high,
            key.other_mode_low,
            key.target_format,
            key.lut_mode,
            key.tile_format,
            key.tile_size,
            key.tile_line_words,
            key.tile_tmem_word,
            key.tile_palette,
            key.tile_s_mode,
            key.tile_mask_s,
            key.tile_shift_s,
            key.tile_t_mode,
            key.tile_mask_t,
            key.tile_shift_t,
            key.tile_low_s,
            key.tile_low_t,
            key.tile_high_s,
            key.tile_high_t,
            key.tile_low_t_parity,
            u8::from(key.flipped_axes),
            stats.calls,
            stats.requested_pixels,
            stats.clipped_pixels,
            stats.elapsed_ns,
            stats.max_call_ns,
            stats.elapsed_ns as f64 / 1_000_000.0,
            stats.max_call_ns as f64 / 1_000_000.0,
            ns_per_clipped_pixel,
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        use fn64_render::{
            NeutralImageFormat, NeutralPixelSize, NeutralTileAddressMode, NeutralTileDescriptor,
            NeutralTileSize,
        };

        #[derive(Clone, Copy)]
        struct Inputs {
            combine: CombineParams,
            other_mode: OtherMode,
            target_format: ColorTargetFormat,
            lut_mode: TextureLutMode,
            descriptor: NeutralTileDescriptor,
            size: NeutralTileSize,
            draw: TexrectDraw,
        }

        impl Inputs {
            fn key(self) -> Key {
                Key::new(
                    self.combine,
                    self.other_mode,
                    self.target_format,
                    self.lut_mode,
                    Some(TexrectTileBinding::try_from_neutral(self.descriptor, self.size).unwrap()),
                    self.draw,
                )
            }
        }

        fn base_inputs() -> Inputs {
            Inputs {
                combine: CombineParams::from_wire(1, 2),
                other_mode: OtherMode::from_wire(3, 4),
                target_format: ColorTargetFormat::Rgba16,
                lut_mode: TextureLutMode::Disabled,
                descriptor: NeutralTileDescriptor {
                    format: NeutralImageFormat::Rgba,
                    size: NeutralPixelSize::Bits4,
                    line_words: 4,
                    tmem_word_address: 7,
                    palette: 3,
                    s_mode: NeutralTileAddressMode::default(),
                    mask_s: 2,
                    shift_s: 1,
                    t_mode: NeutralTileAddressMode::default(),
                    mask_t: 3,
                    shift_t: 2,
                },
                size: NeutralTileSize {
                    low_s: 0,
                    low_t: 0,
                    high_s: 60,
                    high_t: 56,
                },
                draw: TexrectDraw {
                    left: 0,
                    top: 0,
                    right: 8,
                    bottom: 8,
                    s_start: 0,
                    t_start: 0,
                    s_end: 256,
                    t_end: 256,
                    wire_gradients: None,
                    flipped_axes: false,
                    origin_offset_x: 0,
                    origin_offset_y: 0,
                },
            }
        }

        fn base_key() -> Key {
            base_inputs().key()
        }

        #[test]
        fn default_off_requires_the_environment_variable_to_exist() {
            assert!(!env_value_enables(None));
            assert!(!env_value_enables(Some("0")));
            assert!(env_value_enables(Some("")));
            assert!(env_value_enables(Some("1")));
        }

        #[test]
        fn exact_key_denominator_contains_every_requested_field() {
            let base = base_inputs();
            let mut variants = Vec::new();

            let mut input = base;
            input.combine = CombineParams::from_wire(11, 2);
            variants.push(input.key());
            let mut input = base;
            input.combine = CombineParams::from_wire(1, 12);
            variants.push(input.key());
            let mut input = base;
            input.other_mode = OtherMode::from_wire(13, 4);
            variants.push(input.key());
            let mut input = base;
            input.other_mode = OtherMode::from_wire(3, 14);
            variants.push(input.key());
            let mut input = base;
            input.target_format = ColorTargetFormat::Rgba32;
            variants.push(input.key());
            let mut input = base;
            input.lut_mode = TextureLutMode::Rgba16;
            variants.push(input.key());

            let mut input = base;
            input.descriptor.format = NeutralImageFormat::ColorIndex;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.size = NeutralPixelSize::Bits16;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.line_words = 5;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.tmem_word_address = 8;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.palette = 4;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.s_mode.mirror = true;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.s_mode.clamp = true;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.mask_s = 4;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.shift_s = 4;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.t_mode.mirror = true;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.t_mode.clamp = true;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.mask_t = 5;
            variants.push(input.key());
            let mut input = base;
            input.descriptor.shift_t = 5;
            variants.push(input.key());

            let mut input = base;
            input.size.low_s = 4;
            variants.push(input.key());
            let mut input = base;
            input.size.low_t = 4;
            let odd_low_t = input.key();
            assert_eq!(odd_low_t.tile_low_t_parity, 1);
            variants.push(odd_low_t);
            let mut input = base;
            input.size.high_s = 64;
            variants.push(input.key());
            let mut input = base;
            input.size.high_t = 64;
            variants.push(input.key());
            let mut input = base;
            input.draw = input.draw.with_flipped_axes();
            variants.push(input.key());

            let key = base.key();
            assert_eq!(key.tile_line_words, 4);
            assert_eq!(key.tile_tmem_word, 7);
            assert_eq!(key.tile_palette, 3);
            assert_eq!(key.tile_low_s, 0);
            assert_eq!(key.tile_low_t, 0);
            assert_eq!(key.tile_high_s, 60);
            assert_eq!(key.tile_high_t, 56);
            assert_eq!(key.tile_low_t_parity, 0);
            assert!(!key.flipped_axes);

            let mut denominator = std::collections::BTreeSet::from([key]);
            denominator.extend(variants);
            assert_eq!(denominator.len(), 25);
        }

        #[test]
        fn aggregation_tracks_calls_both_pixel_denominators_total_and_maximum() {
            let mut stats = Stats::default();
            stats.note(80, 60, Duration::from_micros(10));
            stats.note(120, 40, Duration::from_micros(40));
            assert_eq!(
                stats,
                Stats {
                    calls: 2,
                    requested_pixels: 200,
                    clipped_pixels: 100,
                    elapsed_ns: 50_000,
                    max_call_ns: 40_000,
                }
            );
        }

        #[test]
        fn final_snapshot_reports_a_partial_interval_with_a_checkable_denominator() {
            let mut census = Census {
                calls: 1,
                keys: BTreeMap::new(),
            };
            census.keys.insert(
                base_key(),
                Stats {
                    calls: 2,
                    requested_pixels: 200,
                    clipped_pixels: 100,
                    elapsed_ns: 50_000,
                    max_call_ns: 40_000,
                },
            );
            let rows = format_report("final", &census);
            assert_eq!(rows.len(), 2);
            assert_eq!(
                rows[0],
                "[fn64-texrect-census] snapshot=final calls=1 keys=1 requested_pixels=200 clipped_pixels=100 elapsed_ns=50000 elapsed_ms=0.050"
            );
            for field in [
                "snapshot=final",
                "rank=1",
                "combine=0x00000001/0x00000002",
                "other=0x00000003/0x00000004",
                "target_fmt=16",
                "lut=0",
                "tile_fmt=0",
                "tile_size=4",
                "line_words=4",
                "tmem_word=7",
                "palette=3",
                "s_mode=0",
                "mask_s=2",
                "shift_s=1",
                "t_mode=0",
                "mask_t=3",
                "shift_t=2",
                "low_s=0",
                "low_t=0",
                "high_s=60",
                "high_t=56",
                "low_t_parity=0",
                "flipped=0",
                "calls=2",
                "requested_pixels=200",
                "clipped_pixels=100",
                "elapsed_ns=50000",
                "max_call_ns=40000",
                "elapsed_ms=0.050",
                "max_call_ms=0.040",
                "ns_per_clipped_pixel=500.00",
            ] {
                assert!(rows[1].split_ascii_whitespace().any(|token| token == field));
            }
        }
    }
}

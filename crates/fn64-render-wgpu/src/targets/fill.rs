//! M4.3.4: `FillRectangle` execution against a color target.
//!
//! A decoded RDP `FILL_RECTANGLE` (opcode `0x36`) targets an RGBA16 or RGBA32
//! color image. Fill cycle bypasses the pixel pipeline; one- and two-cycle
//! `G_FILLRECT` use the same combiner and blender stages as the
//! texture-rectangle path, with zero shade and texel inputs (counted as the
//! Unmodeled diag `rdp.fill_rect_texel_zero` when the program reads a texel)
//! and the per-pixel `NOISE` policy. Copy-cycle
//! `G_FILLRECT` is refused per
//! `fn64-render-reference/src/raster/draw.rs:120-124` ("no guaranteed public
//! result; use `G_TEXRECT`”).
//!
//! ## Coordinate provenance
//!
//! `FillRectangle`'s four wire fields (`raw_dpc/mod.rs:92-114`) are extracted
//! as `(word >> 12) & 0x0fff` from the command's two words -- the same 12-bit
//! field the reference lane extracts at
//! `fn64-render-reference/src/gbi/stream.rs:1087,1313,1337` before dividing
//! by 4.0 to a float pixel coordinate. Both lanes read one identical wire
//! field: this is the public RDP rectangle-coordinate encoding, 10 integer
//! bits + 2 fractional bits (quarter-pixel resolution), matching the
//! Programming Manual's rectangle-command coordinate format (SGI/Nintendo
//! *N64 Programming Manual*, RDP command summary for `FILL_RECTANGLE`;
//! section number not independently reconfirmed here -- this claim rests on
//! the two allowed in-repo sources agreeing on the identical bit-field
//! extraction and its `/4` scale, not on a freshly read Programming Manual
//! page. Loud nonclaim, not a silent shrug: if a future slice needs the
//! literal manual section number, get it from a fresh, cited read of the
//! manual, not from this comment.)
//!
//! Both planning and execution use `resolve_fill_bounds`. Fill cycle
//! includes the lower-right pixel. Combined cycles test pixel centres
//! against half-open edges. In either case the scissor tests pixel centres
//! and selects absolute scanlines, as in the reference raster/draw.rs.
//!
//! ## Z/framebuffer bypass hazard
//!
//! `docs/BASE-RENDERER-BEHAVIOR-MATRIX.md`'s `rdp-command-state-order` row
//! grades this `exact_public`: fill-cycle `G_FILLRECT` "rejects every
//! nonempty Z_CMP/Z_UPD/IM_RD bypass-hazard combination before framebuffer or
//! depth mutation". [`require_safe_fill_cycle_bypass`] ports
//! `fn64-render-reference/src/raster/blend.rs:13-21`'s check (itself citing
//! *Nintendo 64 Functions Reference*, `gDPFillRectangle` "Note" and
//! `gDPSetCycleType` "Notes") onto `crate::state::OtherMode`'s existing
//! `low`/`high` wire words -- same bit positions (`low & 0x0010/0x0020/0x0040`
//! for Z_CMP/Z_UPD/IM_RD, `fn64-render-reference/src/gbi/types.rs:445-455`).
//! This slice adds the check rather than deferring it, since the matrix
//! already asserts it as exact-public fill-cycle behavior, not a gap.

use crate::state::{CycleType, FillColor, OtherMode};

use super::fragment::{
    admitted_cycle_evaluation, combine_one_texel, note_visible_rectangle_blend,
    require_blendable_mode_for, BlendShadeAlphaSource, CombinerPrimitive, DitherSample,
    LodFractionSource, PreparedFragmentTerminal, TexrectBlendRegisters, TexrectExecutionError,
    TexrectFragmentStages, TexrectShading,
};
use super::{
    CandidateColorTarget, ColorTargetFormat, ColorTargetKey, CompletedColorTargetWrite,
    DeviceColorBytes, RdpScissorRect, Rgba8, TargetError, TargetRectangle,
};

/// One RDP fill-cycle bypass hazard bit, decoded from [`OtherMode`]'s wire
/// words. Provenance: `fn64-render-reference/src/gbi/types.rs:445-455`
/// (`depth_compare_enabled`/`depth_update_enabled`/`image_read_enabled`),
/// itself citing *Nintendo 64 Functions Reference* `gDPSetRenderMode`/
/// `gDPSetOtherMode` bit tables for `Z_CMP`(0x0010)/`Z_UPD`(0x0020)/
/// `IM_RD`(0x0040) on the low `SetOtherModes` word.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FillCycleBypassHazards {
    depth_compare: bool,
    depth_update: bool,
    image_read: bool,
}

impl FillCycleBypassHazards {
    const fn is_empty(self) -> bool {
        !self.depth_compare && !self.depth_update && !self.image_read
    }
}

impl core::fmt::Display for FillCycleBypassHazards {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut separator = "";
        for (enabled, name) in [
            (self.depth_compare, "Z_CMP"),
            (self.depth_update, "Z_UPD"),
            (self.image_read, "IM_RD"),
        ] {
            if enabled {
                formatter.write_str(separator)?;
                formatter.write_str(name)?;
                separator = "+";
            }
        }
        Ok(())
    }
}

fn other_mode_fill_cycle_bypass_hazards(other_mode: OtherMode) -> FillCycleBypassHazards {
    FillCycleBypassHazards {
        depth_compare: other_mode.low() & 0x0010 != 0,
        depth_update: other_mode.low() & 0x0020 != 0,
        image_read: other_mode.low() & 0x0040 != 0,
    }
}

/// Rejects an `OtherMode` that retains Z/framebuffer-consumer state while
/// bypassing the RDP pixel pipeline in Fill cycle. See module doc "Z/
/// framebuffer bypass hazard".
fn require_safe_fill_cycle_bypass(other_mode: OtherMode) -> Result<(), FillExecutionError> {
    let hazards = other_mode_fill_cycle_bypass_hazards(other_mode);
    if hazards.is_empty() {
        Ok(())
    } else {
        Err(FillExecutionError::UnsafeFillCycleBypass { hazards })
    }
}

/// The whole-pixel, inclusive-edge rectangle a decoded `FillRectangle`
/// resolves to. Inclusive lower/right edge matches
/// `fn64-render-reference/src/raster/draw.rs:111` ("Fill cycle ... includes
/// the lower/right edge").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FillPixelRectangle {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    row_step: u32,
}

impl FillPixelRectangle {
    pub const fn x0(self) -> u32 {
        self.x0
    }
    pub const fn y0(self) -> u32 {
        self.y0
    }
    pub const fn x1(self) -> u32 {
        self.x1
    }
    pub const fn y1(self) -> u32 {
        self.y1
    }
    pub(crate) const fn row_step(self) -> u32 {
        self.row_step
    }
    pub const fn width(self) -> u32 {
        self.x1 - self.x0 + 1
    }
    pub const fn height(self) -> u32 {
        self.y1 - self.y0 + 1
    }

    /// Whether this rectangle covers every pixel of `extent`.
    ///
    /// Inclusive edges, so the last covered column is `x1`, not `x1 - 1`.
    pub const fn covers(self, extent: super::ColorTargetExtent) -> bool {
        self.row_step == 1
            && self.x0 == 0
            && self.y0 == 0
            && self.x1 + 1 == extent.width()
            && self.y1 + 1 == extent.height()
    }
}

/// Resolves a decoded `FillRectangle`'s four 10.2 wire coordinates to a whole-
/// pixel, inclusive-edge rectangle, returning [`super::PrimitiveClip::Empty`]
/// when the resolved bounds are reversed (`x0 > x1` or `y0 > y1`).
///
/// Fill cycle includes the lower-right pixel. Combined cycles instead
/// test pixel centres against half-open bounds in `resolve_fill_bounds`.
pub fn resolve_fill_pixel_rectangle(
    upper_left_x: u16,
    upper_left_y: u16,
    lower_right_x: u16,
    lower_right_y: u16,
) -> super::PrimitiveClip<FillPixelRectangle> {
    // Matches `fn64-render-reference/src/raster/draw.rs:198-205`:
    // `ulx.ceil()` / `uly.ceil()` = `(raw + 3) >> 2`; `lrx.floor()` / `lry.floor()` = `raw >> 2`.
    let x0 = (u32::from(upper_left_x) + 3) >> 2;
    let y0 = (u32::from(upper_left_y) + 3) >> 2;
    let x1 = u32::from(lower_right_x) >> 2;
    let y1 = u32::from(lower_right_y) >> 2;
    if x0 > x1 || y0 > y1 {
        return super::PrimitiveClip::Empty;
    }
    super::PrimitiveClip::Visible(FillPixelRectangle { x0, y0, x1, y1, row_step: 1 })
}

/// Match the two fill paths in fn64-render-reference raster/draw.rs.
/// Resolve wire edges once for both the write journal and the rasterizer.
pub(crate) fn resolve_fill_bounds(
    rectangle: crate::FillRectangle,
    cycle: CycleType,
    scissor: Option<RdpScissorRect>,
    width: u32,
    height: u32,
) -> super::PrimitiveClip<super::ClippedPixelBounds> {
    let (columns, rows) = match cycle {
        CycleType::Fill => {
            let super::PrimitiveClip::Visible(rect) = resolve_fill_pixel_rectangle(
                rectangle.upper_left_x(),
                rectangle.upper_left_y(),
                rectangle.lower_right_x(),
                rectangle.lower_right_y(),
            ) else {
                return super::PrimitiveClip::Empty;
            };
            (rect.x0..rect.x1 + 1, rect.y0..rect.y1 + 1)
        }
        CycleType::OneCycle | CycleType::TwoCycle => {
            let centre = |q: u16| (u32::from(q) + 1) >> 2;
            (
                centre(rectangle.upper_left_x())..centre(rectangle.lower_right_x()),
                centre(rectangle.upper_left_y())..centre(rectangle.lower_right_y()),
            )
        }
        CycleType::Copy => unreachable!("Copy-cycle fills are refused before clipping"),
    };
    super::clip_texrect_pixel_bounds_for_cycle(columns, rows, scissor, width, height, cycle)
}

pub(in crate::targets) fn clip_fill_rectangle(
    rectangle: crate::FillRectangle,
    cycle: CycleType,
    scissor: RdpScissorRect,
    key: ColorTargetKey,
) -> super::PrimitiveClip<FillPixelRectangle> {
    let extent = key.extent();
    let super::PrimitiveClip::Visible(bounds) =
        resolve_fill_bounds(rectangle, cycle, Some(scissor), extent.width(), extent.height())
    else {
        return super::PrimitiveClip::Empty;
    };
    super::PrimitiveClip::Visible(FillPixelRectangle {
        x0: bounds.left(),
        y0: bounds.top(),
        x1: bounds.right() - 1,
        y1: bounds.bottom() - 1,
        row_step: bounds.row_step(),
    })
}

/// 5-bit-per-channel expansion, matching
/// `fn64-render-reference/src/raster/draw.rs:132-134` bit-for-bit:
/// `(value << 3) | (value >> 2)`.
const fn expand_five(value: u8) -> u8 {
    (value << 3) | (value >> 2)
}

/// Decodes one RDP fill-cycle `FillRectangle` pixel color for the pixel at
/// column `x` (target-relative, not rectangle-relative), matching
/// `fn64-render-reference/src/raster/draw.rs:130-190`'s `CycleType::Fill`
/// branch for intensity (period 4), RGBA16 (period 2) and RGBA32 (period 1).
pub fn decode_fill_cycle_pixel(fill_color: FillColor, format: ColorTargetFormat, x: u32) -> Rgba8 {
    match format {
        ColorTargetFormat::Index8 => {
            let i = fill_color.value().to_be_bytes()[(x & 3) as usize];
            Rgba8::new(i, i, i, 255)
        }
        ColorTargetFormat::Rgba16 => {
            let halfword = if x.is_multiple_of(2) {
                (fill_color.value() >> 16) as u16
            } else {
                fill_color.value() as u16
            };
            Rgba8::new(
                expand_five(((halfword >> 11) & 0x1f) as u8),
                expand_five(((halfword >> 6) & 0x1f) as u8),
                expand_five(((halfword >> 1) & 0x1f) as u8),
                if halfword & 1 != 0 { 255 } else { 0 },
            )
        }
        ColorTargetFormat::Rgba32 => {
            let [red, green, blue, alpha_coverage] = fill_color.rgba32();
            let alpha = expand_five(alpha_coverage & 0x1f);
            Rgba8::new(red, green, blue, alpha)
        }
    }
}

/// Why an RDP `FillRectangle` could not be executed against a color target.
/// Every variant is a loud rejection, per AGENTS.md "loud traps, no silent
/// shrugs" -- none of them mutate the target.
///
/// **Not `Eq`**, for the same reason [`TexrectExecutionError`] is not: the
/// `CombinedPipeline` variant carries one, and two of ITS variants carry the
/// `f32` texcoord that was refused. An `Eq` impl over `f32` would have to
/// claim a total equality NaN does not satisfy. `PartialEq` is what this
/// error genuinely supports, and it gained that constraint the moment the
/// combined-cycle path started forwarding the texrect pipeline's errors
/// rather than duplicating them.
#[derive(Clone, Debug, PartialEq)]
pub enum FillExecutionError {
    NotFillCycle,
    UnsupportedCombinedCycle {
        cycle_type: CycleType,
    },
    MissingCombinedState {
        register: &'static str,
    },
    CombinedPipeline(TexrectExecutionError),
    UnsafeFillCycleBypass {
        hazards: FillCycleBypassHazards,
    },
    Target(TargetError),
    MissingResidentBytes {
        key: ColorTargetKey,
    },
    /// A partial fill into a brand-new target arrived with no seed bytes,
    /// so the pixels it does not paint have no real value to take.
    ///
    /// Loud rather than zero-filled. The zeros are what the old
    /// `PartialNewTargetInitialization` refusal was protecting against, and
    /// they are observable: the differential measured `wgpu: 0x0000`
    /// against a `0xffff` key for exactly this shape.
    MissingSeedBytes {
        key: ColorTargetKey,
        rectangle: FillPixelRectangle,
    },
}

impl core::fmt::Display for FillExecutionError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotFillCycle => {
                write!(formatter, "execute_fill_rectangle requires CycleType::Fill")
            }
            Self::UnsupportedCombinedCycle { cycle_type } => write!(
                formatter,
                "execute_combined_fill_rectangle_owned requires one- or two-cycle mode, got {cycle_type:?}"
            ),
            Self::MissingCombinedState { register } => write!(
                formatter,
                "execute_combined_fill_rectangle_owned requires command-position {register} state"
            ),
            Self::CombinedPipeline(error) => write!(formatter, "combined FillRectangle: {error}"),
            Self::UnsafeFillCycleBypass { hazards } => write!(
                formatter,
                "FillRectangle in Fill cycle retains unsafe {hazards} state; the public fill \
                 contract requires G_RM_NOOP/G_RM_NOOP2 (a depth read can hang the RDP)"
            ),
            Self::Target(error) => write!(formatter, "{error}"),
            Self::MissingResidentBytes { key } => write!(
                formatter,
                "execute_fill_rectangle requires resident_bytes for already-resident target \
                 {key:?}; treating a resident candidate as if it had no prior content would \
                 silently discard everything outside the claimed rectangle"
            ),
            Self::MissingSeedBytes { key, rectangle } => write!(
                formatter,
                "FillRectangle {rectangle:?} into brand-new target {key:?} has no seed \
                 bytes; untouched, blended, or alpha-rejected pixels would be fabricated zeros \
                 rather than the guest's own framebuffer content"
            ),
        }
    }
}

impl std::error::Error for FillExecutionError {}

impl From<TargetError> for FillExecutionError {
    fn from(error: TargetError) -> Self {
        Self::Target(error)
    }
}

impl From<TexrectExecutionError> for FillExecutionError {
    fn from(error: TexrectExecutionError) -> Self {
        Self::CombinedPipeline(error)
    }
}

/// Depth attachment and mode state for combined-cycle `FillRectangle` and
/// `TextureRectangle` draws (`Z_SOURCE_SEL` / `Z_COMPARE_EN` / `Z_UPDATE_EN`).
pub(crate) struct RectangleDepth<'a> {
    pub cells: super::DepthCells<'a>,
    pub compare: bool,
    pub mode: crate::state::DepthMode,
    pub source_is_primitive: bool,
    pub prim_depth: Option<crate::PrimDepth>,
}

impl RectangleDepth<'_> {
    #[inline(always)]
    pub(crate) fn fragment_z_dz(&self) -> (u32, u16) {
        if self.source_is_primitive {
            match self.prim_depth {
                Some(prim) => (u32::from(prim.z() & 0x7fff) << 3, prim.dz()),
                None => (0, 0),
            }
        } else {
            (0, 0)
        }
    }

    #[inline(always)]
    pub(crate) fn passes(
        &self,
        pixel_index: usize,
        effective_coverage: crate::Coverage,
        memory_coverage: crate::Coverage,
        image_read_enabled: bool,
    ) -> bool {
        if !self.compare {
            return true;
        }
        let super::DepthCell { z: mem_z, dz: mem_delta, .. } = self.cells.read(pixel_index);
        let (frag_z, frag_dz) = self.fragment_z_dz();
        let relations = crate::depth_mode::relations(frag_z.min(0x3ffff), frag_dz, mem_z, mem_delta);
        let mem_count = if image_read_enabled {
            memory_coverage.count()
        } else {
            crate::Coverage::FULL.count()
        };
        let im_rd_wraps = effective_coverage.count() + mem_count > crate::Coverage::FULL.count();
        match crate::depth_mode::depth_mode_decision(self.mode, relations, im_rd_wraps) {
            crate::depth_mode::DepthModeDecision::Pass => true,
            crate::depth_mode::DepthModeDecision::Reject => false,
            crate::depth_mode::DepthModeDecision::PassWithoutInterpenetrationAdjustment => {
                super::raw_triangle::count_unadjusted_interpenetration();
                true
            }
        }
    }

    #[inline(always)]
    pub(crate) fn commit(&mut self, pixel_index: usize) {
        let (frag_z, frag_dz) = self.fragment_z_dz();
        self.cells.store(pixel_index, super::DepthCell::drawn(frag_z, frag_dz));
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_combined_fill_rectangle_owned(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    combine: crate::CombineParams,
    env_color: crate::Color4,
    prim_color: crate::PrimColor,
    blend_color: crate::Color4,
    fog_color: crate::Color4,
    rectangle: crate::FillRectangle,
    scissor: RdpScissorRect,
    draw_ordinal: u64,
    resident_bytes: &mut Option<Vec<u8>>,
    coverage: &mut Option<super::ColorCoverageState>,
) -> Result<super::PrimitiveClip<CompletedColorTargetWrite>, FillExecutionError> {
    execute_combined_fill_rectangle_with_depth(
        candidate,
        other_mode,
        combine,
        env_color,
        prim_color,
        blend_color,
        fog_color,
        rectangle,
        scissor,
        draw_ordinal,
        resident_bytes,
        coverage,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_combined_fill_rectangle_with_depth(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    combine: crate::CombineParams,
    env_color: crate::Color4,
    prim_color: crate::PrimColor,
    blend_color: crate::Color4,
    fog_color: crate::Color4,
    rectangle: crate::FillRectangle,
    scissor: RdpScissorRect,
    draw_ordinal: u64,
    resident_bytes: &mut Option<Vec<u8>>,
    coverage: &mut Option<super::ColorCoverageState>,
    mut depth: Option<RectangleDepth<'_>>,
) -> Result<super::PrimitiveClip<CompletedColorTargetWrite>, FillExecutionError> {
    let evaluation = match other_mode.cycle_type() {
        CycleType::OneCycle | CycleType::TwoCycle => {
            admitted_cycle_evaluation(other_mode.cycle_type())?
        }
        cycle_type => return Err(FillExecutionError::UnsupportedCombinedCycle { cycle_type }),
    };
    let cycles = evaluation
        .validated_cycles()
        .expect("one- and two-cycle modes always evaluate a combiner program");
    // Both texel inputs read the zero texel and LOD_FRACTION evaluates to 0:
    // a FillRectangle carries no texture coordinates or per-pixel LOD stage.
    let shading = TexrectShading::new(combine, env_color, prim_color)
        .validate_combiner_program_for_tiles(
            CombinerPrimitive::FillRectangle,
            cycles,
            true,
            true,
            LodFractionSource::Zero,
        )?
        .with_noise_draw(draw_ordinal)
        .with_noise_target_generation(candidate.generation().get());
    if shading.tile_usage(cycles).needs_any() {
        fn64_diag::hit(fn64_diag::Kind::Unmodeled, "rdp.fill_rect_texel_zero");
    }
    let base_inputs = shading.base_inputs();
    let noise = shading.fragment_noise();
    let blend_registers = TexrectBlendRegisters::new(blend_color, fog_color);
    let blend_state = blend_registers.mode_state(other_mode);
    require_blendable_mode_for(
        blend_state,
        BlendShadeAlphaSource::RectangleZero,
    )?;
    let stages = TexrectFragmentStages::try_new_with_dither(
        other_mode,
        blend_color,
        Some(DitherSample::new(shading.draw_noise(), 0, 0)),
    )?;

    let key = candidate.key();
    let super::PrimitiveClip::Visible(clipped) =
        clip_fill_rectangle(rectangle, other_mode.cycle_type(), scissor, key)
    else {
        return Ok(super::PrimitiveClip::Empty);
    };
    note_visible_rectangle_blend(blend_state);
    let claimed = TargetRectangle::try_new(
        clipped.x0(),
        clipped.y0(),
        clipped.width(),
        clipped.height(),
    )?;
    candidate.plan_rows(claimed)?;
    let format = key.format();
    let extent = key.extent();
    let bytes_per_pixel = format.bytes_per_pixel() as usize;
    let full_len = (extent.pixels() as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or(TargetError::PixelBufferLengthOverflow {
            pixels: extent.pixels() as usize,
            bytes_per_pixel: format.bytes_per_pixel(),
        })?;
    let mut bytes = match resident_bytes.take() {
        Some(existing) if existing.len() == full_len => existing,
        Some(existing) => {
            return Err(TargetError::CompletedByteLengthMismatch {
                key,
                generation: candidate.generation(),
                expected: full_len,
                actual: existing.len(),
            }
            .into())
        }
        None if candidate.predecessor().is_some() => {
            return Err(FillExecutionError::MissingResidentBytes { key })
        }
        None => {
            return Err(FillExecutionError::MissingSeedBytes {
                key,
                rectangle: clipped,
            })
        }
    };

    let mut coverage_state = super::ColorCoverageState::for_draw(coverage.take(), key, &bytes);

    // Combined fill registers and the zero texel are constant across the
    // entire rectangle; only `NOISE` varies per pixel.
    let constant_rgba = combine_one_texel(shading.combine(), base_inputs, [0; 4], evaluation);
    let prepared_terminal = PreparedFragmentTerminal::new(format, blend_state, stages);
    let aa_en = other_mode.antialias_enabled();
    let im_rd = other_mode.image_read_enabled();
    let cells = coverage_state.cells_mut();
    let stride_pixels = extent.width() as usize;
    // Color publication stops at the resident prefix. A separately backed
    // Z image can still receive fragments in the padded end of the row.
    if noise.is_none() {
        let eff_cov = prepared_terminal.pixel_coverage(crate::Coverage::FULL, constant_rgba[3]);
        if aa_en && eff_cov.count() == 0 {
            // Every pixel in the rectangle has zero effective coverage.
        } else if depth.is_none()
            && prepared_terminal.try_fill_rgba16_constant_rect(
                &mut bytes,
                cells,
                stride_pixels,
                clipped.x0(),
                clipped.x1(),
                clipped.y0(),
                clipped.y1(),
                clipped.row_step(),
                constant_rgba,
                eff_cov,
            )
        {
            // Fast bit-exact constant RGBA16 fill handled the full rectangle.
        } else {
            for y in (clipped.y0()..=clipped.y1()).step_by(clipped.row_step() as usize) {
                let row_base = y as usize * stride_pixels;
                for x in clipped.x0()..=clipped.x1() {
                    let pixel_index = row_base + x as usize;
                    let offset = pixel_index * bytes_per_pixel;
                    let mem_cov = crate::Coverage::new(cells[pixel_index]);
                    if let Some(d) = depth.as_ref() {
                        if !d.passes(pixel_index, eff_cov, mem_cov, im_rd) {
                            continue;
                        }
                    }
                    let outcome = prepared_terminal.execute_with_pixel_coverage(
                        &mut bytes[offset..offset + bytes_per_pixel],
                        constant_rgba,
                        x,
                        y,
                        eff_cov,
                        mem_cov,
                        0,
                    )?;
                    cells[pixel_index] = outcome.destination.count();
                    if outcome.commit_depth {
                        if let Some(d) = depth.as_mut() {
                            d.commit(pixel_index);
                        }
                    }
                }
            }
        }
    } else {
        let noise = noise.expect("noise.is_some() in else branch");
        for y in (clipped.y0()..=clipped.y1()).step_by(clipped.row_step() as usize) {
            let row_base = y as usize * stride_pixels;
            for x in clipped.x0()..=clipped.x1() {
                let rgba = combine_one_texel(
                    shading.combine(),
                    crate::CombinerInputs {
                        noise: noise.unit(x, y),
                        ..base_inputs
                    },
                    [0; 4],
                    evaluation,
                );
                let pixel_index = row_base + x as usize;
                let offset = pixel_index * bytes_per_pixel;
                let mem_cov = crate::Coverage::new(cells[pixel_index]);
                let eff_cov = prepared_terminal.pixel_coverage(crate::Coverage::FULL, rgba[3]);
                if aa_en && eff_cov.count() == 0 {
                    continue;
                }
                if let Some(d) = depth.as_ref() {
                    if !d.passes(pixel_index, eff_cov, mem_cov, im_rd) {
                        continue;
                    }
                }
                let outcome = prepared_terminal.execute_with_pixel_coverage(
                    &mut bytes[offset..offset + bytes_per_pixel],
                    rgba,
                    x,
                    y,
                    eff_cov,
                    mem_cov,
                    0,
                )?;
                cells[pixel_index] = outcome.destination.count();
                if outcome.commit_depth {
                    if let Some(d) = depth.as_mut() {
                        d.commit(pixel_index);
                    }
                }
            }
        }
    }

    let device_bytes = DeviceColorBytes::new_for_fill(key, candidate.generation(), format, bytes)?;
    Ok(super::PrimitiveClip::Visible(
        CompletedColorTargetWrite::new_for_fill(
            key,
            candidate.generation(),
            key.range(),
            claimed,
            device_bytes,
            Some(coverage_state),
        ),
    ))
}

/// Executes one decoded fill-cycle `FillRectangle` against `candidate`,
/// producing a [`CompletedColorTargetWrite`] the caller admits via
/// [`CandidateColorTarget::admit_completed_initialization`]. `resident_bytes`
/// is the target's current full-extent device bytes for a resident
/// (`predecessor.is_some()`) candidate -- required in that case
/// ([`FillExecutionError::MissingResidentBytes`] rejects `None` rather than
/// assuming the untouched rows are zero, which would silently discard real
/// content). `None` is only valid for a brand-new target, which this
/// executor still only accepts a full-extent rectangle for (the admission
/// function enforces that; see `targets/mod.rs`
/// `PartialNewTargetInitialization`).
///
/// No combiner, triangle, texture, or depth behavior; Fill cycle only. Not a
/// GPU/wgpu call: this is a CPU-side executor writing the same
/// [`DeviceColorBytes`] domain the M3.3c GPU raster path also produces, and
/// they compose at the identical `CompletedColorTargetWrite`/
/// `admit_completed_initialization` seam by construction. No performance or
/// pixel-shader parity is claimed.
///
/// `rectangle` is the real `crate::FillRectangle` decode payload (as
/// produced by `crate::raw_dpc::decode_raw_dpc`) -- this is the first
/// production (non-test) caller of that decode payload; `raw_dpc::plan_fill`
/// only ever produced a resource-journal entry for it, never executed it
/// against a target (see module doc).
#[cfg(test)]
pub fn execute_fill_rectangle(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    fill_color: FillColor,
    rectangle: crate::FillRectangle,
    scissor: RdpScissorRect,
    resident_bytes: Option<&[u8]>,
) -> Result<super::PrimitiveClip<CompletedColorTargetWrite>, FillExecutionError> {
    let mut owned = resident_bytes.map(<[u8]>::to_vec);
    execute_fill_rectangle_owned(
        candidate,
        other_mode,
        fill_color,
        rectangle,
        scissor,
        &mut owned,
        &mut None,
    )
}

/// Ownership-preserving production form of [`execute_fill_rectangle`].
/// Intermediate commands already own the complete target, so consuming that
/// allocation avoids a full-target clone for every rectangle in a packet.
pub(crate) fn execute_fill_rectangle_owned(
    candidate: &CandidateColorTarget,
    other_mode: OtherMode,
    fill_color: FillColor,
    rectangle: crate::FillRectangle,
    scissor: RdpScissorRect,
    resident_bytes: &mut Option<Vec<u8>>,
    coverage: &mut Option<super::ColorCoverageState>,
) -> Result<super::PrimitiveClip<CompletedColorTargetWrite>, FillExecutionError> {
    if !matches!(other_mode.cycle_type(), CycleType::Fill) {
        return Err(FillExecutionError::NotFillCycle);
    }
    require_safe_fill_cycle_bypass(other_mode)?;

    let key = candidate.key();
    let super::PrimitiveClip::Visible(clipped) =
        clip_fill_rectangle(rectangle, other_mode.cycle_type(), scissor, key)
    else {
        return Ok(super::PrimitiveClip::Empty);
    };
    let rectangle = TargetRectangle::try_new(
        clipped.x0(),
        clipped.y0(),
        clipped.width(),
        clipped.height(),
    )?;
    let plan = candidate.plan_rows(rectangle)?;

    let format = key.format();
    let extent = key.extent();
    let bytes_per_pixel = format.bytes_per_pixel() as usize;
    let full_len = (extent.pixels() as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or(TargetError::PixelBufferLengthOverflow {
            pixels: extent.pixels() as usize,
            bytes_per_pixel: format.bytes_per_pixel(),
        })?;

    let mut bytes = match resident_bytes.take() {
        Some(existing) => {
            if existing.len() != full_len {
                return Err(TargetError::CompletedByteLengthMismatch {
                    key,
                    generation: candidate.generation(),
                    expected: full_len,
                    actual: existing.len(),
                }
                .into());
            }
            existing
        }
        None if candidate.predecessor().is_some() => {
            // A resident candidate's untouched rows must come from its prior
            // generation's real content, never from an assumed-zero buffer:
            // treating "no resident_bytes given" as "the rest of the target
            // is zero" would silently discard every row outside this fill's
            // claimed rectangle the instant a caller forgets to thread the
            // prior generation's bytes through. Loud trap, not a fallback.
            return Err(FillExecutionError::MissingResidentBytes { key });
        }
        // A brand-new target with no seed. Legitimate ONLY when this fill
        // covers the whole target, because then every byte of the buffer is
        // about to be overwritten and the initial content is unobservable.
        //
        // A partial fill reaching here would publish fabricated zeros
        // outside its rectangle -- measured, not hypothesised: before the
        // seed existed, the differential reported `wgpu: 0x0000` where both
        // the reference and the hand-derived key say `0xffff`. So it is
        // refused by name instead.
        None if clipped.covers(extent) => vec![0u8; full_len],
        None => {
            return Err(FillExecutionError::MissingSeedBytes {
                key,
                rectangle: clipped,
            })
        }
    };

    let mut coverage_state = super::ColorCoverageState::for_draw(coverage.take(), key, &bytes);

    let fill_word = fill_color.value();
    let fill_be = fill_word.to_be_bytes();
    let rgba16_even_cov = if (fill_word >> 16) & 1 != 0 {
        crate::Coverage::FULL
    } else {
        crate::Coverage::new(1)
    };
    let rgba16_odd_cov = if fill_word & 1 != 0 {
        crate::Coverage::FULL
    } else {
        crate::Coverage::new(1)
    };
    let rgba32_cov = crate::Coverage::from_stored(fill_be[3] >> 5);

    for row in plan.rows().step_by(clipped.row_step() as usize) {
        let first_pixel = row.first_pixel() as usize;
        let pixel_count = row.pixel_count() as usize;
        let target_x0 = row.first_pixel() % extent.width();
        let row_slice =
            &mut bytes[first_pixel * bytes_per_pixel..(first_pixel + pixel_count) * bytes_per_pixel];
        match format {
            ColorTargetFormat::Index8 => {
                let mut pattern = fill_be;
                pattern.rotate_left((target_x0 & 3) as usize);
                let mut chunks = row_slice.chunks_exact_mut(4);
                for chunk in &mut chunks {
                    chunk.copy_from_slice(&pattern);
                }
                let rem = chunks.into_remainder();
                rem.copy_from_slice(&pattern[..rem.len()]);
                coverage_state.fill_exact_range(first_pixel, pixel_count, crate::Coverage::FULL);
            }
            ColorTargetFormat::Rgba16 => {
                let pattern = if target_x0.is_multiple_of(2) {
                    fill_be
                } else {
                    [fill_be[2], fill_be[3], fill_be[0], fill_be[1]]
                };
                if pattern[0] == pattern[2] && pattern[1] == pattern[3] && pattern[0] == pattern[1]
                {
                    row_slice.fill(pattern[0]);
                } else {
                    let mut chunks = row_slice.chunks_exact_mut(4);
                    for chunk in &mut chunks {
                        chunk.copy_from_slice(&pattern);
                    }
                    let rem = chunks.into_remainder();
                    if rem.len() == 2 {
                        rem[0] = pattern[0];
                        rem[1] = pattern[1];
                    }
                }
                if rgba16_even_cov == rgba16_odd_cov {
                    coverage_state.fill_exact_range(first_pixel, pixel_count, rgba16_even_cov);
                } else if target_x0.is_multiple_of(2) {
                    coverage_state.fill_exact_alternating(
                        first_pixel,
                        pixel_count,
                        rgba16_even_cov,
                        rgba16_odd_cov,
                    );
                } else {
                    coverage_state.fill_exact_alternating(
                        first_pixel,
                        pixel_count,
                        rgba16_odd_cov,
                        rgba16_even_cov,
                    );
                }
            }
            ColorTargetFormat::Rgba32 => {
                let pattern = [
                    fill_be[0],
                    fill_be[1],
                    fill_be[2],
                    expand_five(fill_be[3] & 0x1f),
                ];
                for chunk in row_slice.chunks_exact_mut(4) {
                    chunk.copy_from_slice(&pattern);
                }
                coverage_state.fill_exact_range(first_pixel, pixel_count, rgba32_cov);
            }
        }
    }

    let device_bytes = DeviceColorBytes::new_for_fill(key, candidate.generation(), format, bytes)?;

    Ok(super::PrimitiveClip::Visible(
        CompletedColorTargetWrite::new_for_fill(
            key,
            candidate.generation(),
            key.range(),
            rectangle,
            device_bytes,
            Some(coverage_state),
        ),
    ))
}

#[cfg(test)]
mod tests;

use super::*;
use crate::targets::fragment::CombinerProgramCycles;
use crate::targets::raw_triangle::lod::{uses_lod, LodFraction, TexrectLod};
use crate::CycleType;

/// The already-decoded S10.5 texture-coordinate endpoints and pixel extent
/// one admitted `TextureRectangle` rasterizes over.
///
/// Constructed by [`TexrectDraw::try_from_viewport_and_texcoords`] from the
/// decoder's own `RectViewportPixels` plus the two texcoord pairs RT64's
/// `texture_rectangle_vertices` produced, never from the wire corners.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TexrectDraw {
    pub(super) left: u32,
    pub(super) top: u32,
    /// Half-open, matching `RectViewportPixels`' own convention.
    pub(super) right: u32,
    pub(super) bottom: u32,
    pub(super) s_start: i32,
    pub(super) t_start: i32,
    pub(super) s_end: i32,
    pub(super) t_end: i32,
    pub(super) wire_gradients: Option<(i16, i16, bool)>,
    pub(super) flipped_axes: bool,
    /// Pixels skipped from the original texture origin, including any
    /// fractional wire rounding and the intersection with x,y >= 0.
    pub(super) origin_offset_x: u32,
    pub(super) origin_offset_y: u32,
}

/// With maximum level zero only detail can vary, and only TEXEL0 moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::targets) enum TexrectSampling {
    Fixed,
    VariableDetail {
        lod: TexrectLod,
        usage: CombinerTileUsage,
    },
}

/// How a `TextureRectangle` supplies `LOD_FRACTION` to the color combiner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::targets) enum TexrectLodFraction {
    /// Combiner does not read `LOD_FRACTION`, or the LOD stage produces one
    /// constant fraction across every pixel of the rectangle.
    Constant(f32),
    /// Fractional S/T steps under sharpen or detail vary `LOD_FRACTION`
    /// between adjacent pixels.
    PerPixel(TexrectLod),
}

impl TexrectDraw {
    /// The journal and the rasterizer intersect the same signed interval
    /// with the screen before applying the scissor and target dimensions.
    pub(crate) fn screen_bounds(viewport: RectViewportPixels) -> [core::ops::Range<u32>; 2] {
        [
            viewport.left.max(0) as u32..viewport.right.max(0) as u32,
            viewport.top.max(0) as u32..viewport.bottom.max(0) as u32,
        ]
    }

    /// Largest absolute S10.5 coordinate (`1/32` texel units) inside IEEE-754
    /// `f32`'s contiguous exact-integer range (`[-2^24, 2^24]`, i.e.
    /// `±524_288.0` texels). Every 16-byte wire `TextureRectangle` endpoint
    /// (`|lrs|, |lrt| < 2^21`) falls well inside this bound.
    pub const MAX_EXACT_S10_5: i32 = 1 << 24;

    /// Recovers the integer S10.5 endpoints from the `f32` texcoords RT64's
    /// `texture_rectangle_vertices` emitted, and validates the pixel extent.
    ///
    /// `texture_rectangle_vertices` computes `u1 = uls as f32 / 32.0` and
    /// `u2 = lrs as f32 / 32.0` from `i32` S10.5 values; multiplying by 32
    /// recovers the integer exactly for every value the 12-bit wire field
    /// and the `lrs`/`lrt` accumulation can produce, because those stay far
    /// inside f32's 24-bit exactly-representable integer range. Half-open
    /// `lower_right` endpoints and multi-wrap gradients routinely reach or
    /// exceed `1024.0` (`32768 = i16::MAX + 1`) or step below `-1024.0`
    /// (`-32769 = i16::MIN - 1`), so the un-wrapped `i32` endpoints are
    /// retained for monotonic linear stepping and wrapped modularly into
    /// signed 16-bit S10.5 per pixel (`as i16`), matching
    /// `fn64-render-reference`'s `TextureCoordinateS10_5::from_texels_bounded`.
    pub fn try_from_viewport_and_texcoords(
        viewport: RectViewportPixels,
        upper_left: [f32; 2],
        lower_right: [f32; 2],
    ) -> Result<Self, TexrectExecutionError> {
        if viewport.right <= viewport.left || viewport.bottom <= viewport.top {
            return Err(TexrectExecutionError::EmptyViewport { viewport });
        }
        let max_exact = Self::MAX_EXACT_S10_5 as f32;
        let recover = |value: f32, axis: TexrectAxis| -> Result<i32, TexrectExecutionError> {
            let scaled = value * 32.0;
            if !scaled.is_finite() || scaled.fract() != 0.0 {
                return Err(TexrectExecutionError::NonIntegralTexcoord { axis, value });
            }
            if scaled < -max_exact || scaled > max_exact {
                return Err(TexrectExecutionError::TexcoordOutOfRange { axis, value });
            }
            Ok(scaled as i32)
        };
        let [columns, rows] = Self::screen_bounds(viewport);
        Ok(Self {
            left: columns.start,
            top: rows.start,
            right: columns.end,
            bottom: rows.end,
            s_start: recover(upper_left[0], TexrectAxis::S)?,
            t_start: recover(upper_left[1], TexrectAxis::T)?,
            s_end: recover(lower_right[0], TexrectAxis::S)?,
            t_end: recover(lower_right[1], TexrectAxis::T)?,
            wire_gradients: None,
            flipped_axes: false,
            origin_offset_x: viewport.left.min(0).unsigned_abs(),
            origin_offset_y: viewport.top.min(0).unsigned_abs(),
        })
    }

    /// Constructs a `TexrectDraw` directly from a planned wire viewport,
    /// S10.5 `(uls, ult)`, S5.10 `(dsdx, dtdy)`, and `(origin_offset_x,
    /// origin_offset_y)` from `(ulx.floor(), uly.floor())`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_from_planned_wire(
        viewport: RectViewportPixels,
        uls: i16,
        ult: i16,
        dsdx: i16,
        dtdy: i16,
        copy_mode: bool,
        flipped_axes: bool,
        origin_offset_x: u32,
        origin_offset_y: u32,
    ) -> Result<Self, TexrectExecutionError> {
        if viewport.right <= viewport.left || viewport.bottom <= viewport.top {
            return Err(TexrectExecutionError::EmptyViewport { viewport });
        }
        let s_start = i32::from(uls);
        let t_start = i32::from(ult);
        let [columns, rows] = Self::screen_bounds(viewport);
        Ok(Self {
            left: columns.start,
            top: rows.start,
            right: columns.end,
            bottom: rows.end,
            s_start,
            t_start,
            s_end: s_start,
            t_end: t_start,
            wire_gradients: Some((dsdx, dtdy, copy_mode)),
            flipped_axes,
            origin_offset_x: origin_offset_x + viewport.left.min(0).unsigned_abs(),
            origin_offset_y: origin_offset_y + viewport.top.min(0).unsigned_abs(),
        })
    }

    pub(crate) const fn origin_offset_x(self) -> u32 {
        self.origin_offset_x
    }

    pub(crate) const fn origin_offset_y(self) -> u32 {
        self.origin_offset_y
    }

    /// Attaches the original wire S5.10 `(dsdx, dtdy)` gradients so per-pixel
    /// stepping does not lose low-5-bit remainders to `texture_rectangle_vertices`'
    /// `>> 7` endpoint floor (avoiding double-flooring on negative fractional
    /// gradients). In `Copy` cycle `dsdx` advances 4 pixels per step (`1/128`
    /// S10.5 per unit); in `OneCycle`/`TwoCycle` both axes step at `1/32`.
    pub const fn with_wire_gradients(mut self, dsdx: i16, dtdy: i16, copy_mode: bool) -> Self {
        self.wire_gradients = Some((dsdx, dtdy, copy_mode));
        self
    }

    /// Selects `TextureRectangleFlip` stepping: S advances down rows and T
    /// advances across columns. The endpoint construction has already
    /// swapped the rectangle width/height domains, so the rasterizer only
    /// swaps which screen axis consumes each endpoint pair.
    pub const fn with_flipped_axes(mut self) -> Self {
        self.flipped_axes = true;
        self
    }

    pub const fn left(self) -> u32 {
        self.left
    }

    pub const fn top(self) -> u32 {
        self.top
    }

    pub const fn right(self) -> u32 {
        self.right
    }

    pub const fn bottom(self) -> u32 {
        self.bottom
    }

    pub const fn width(self) -> u32 {
        self.right - self.left
    }

    pub const fn height(self) -> u32 {
        self.bottom - self.top
    }

    // Endpoint interpolation divides by the original span, even when the
    // first visible pixel lies partway along the ramp. Wire gradients use
    // their own fixed divisors.
    fn endpoint_spans(self) -> (u32, u32) {
        (
            self.width() + self.origin_offset_x,
            self.height() + self.origin_offset_y,
        )
    }

    /// The S10.5 coordinate sampled at pixel column `column` of this
    /// rectangle (0-based within the rectangle, not the image).
    ///
    /// Linear in the rectangle's own span, matching the constant `dsdx` the
    /// wire command carries: `lrs = uls + dsdx * uvWidth >> 7`, so
    /// `(lrs - uls)` divided by the pixel width recovers `dsdx` scaled to
    /// one pixel. Computed as a rational step rather than an accumulated
    /// per-pixel add so a rounding error cannot compound across the row --
    /// the numerator stays exact in `i64` for every value the S10.5 range
    /// and a 12-bit rectangle width can produce.
    ///
    /// Euclidean division (flooring toward `-infinity`) matches the RDP's
    /// arithmetic fixed-point right shift and `fn64-render-reference`'s
    /// `TextureCoordinateS10_5::from_texels_bounded` `.floor()`, followed by
    /// modular reduction modulo `2^16` into signed 16-bit S10.5 (`as i16`).
    pub fn s_at(self, column: u32) -> i16 {
        let step_col = column + self.origin_offset_x;
        match self.wire_gradients {
            Some((dsdx, _, copy_mode)) => {
                step_wire_gradient(self.s_start, dsdx, step_col, if copy_mode { 128 } else { 32 })
            }
            None => step_axis(self.s_start, self.s_end, step_col, self.endpoint_spans().0),
        }
    }

    /// The S10.5 T coordinate sampled at pixel row `row` of this rectangle.
    pub fn t_at(self, row: u32) -> i16 {
        let step_row = row + self.origin_offset_y;
        match self.wire_gradients {
            Some((_, dtdy, _)) => step_wire_gradient(self.t_start, dtdy, step_row, 32),
            None => step_axis(self.t_start, self.t_end, step_row, self.endpoint_spans().1),
        }
    }

    /// The S/T pair at one destination pixel, applying opcode `0x25`'s
    /// transposed screen-axis assignment when requested.
    #[inline]
    pub fn coordinates_at(self, column: u32, row: u32) -> (i16, i16) {
        if self.flipped_axes {
            let step_col = column + self.origin_offset_x;
            let step_row = row + self.origin_offset_y;
            match self.wire_gradients {
                Some((dsdx, dtdy, copy_mode)) => (
                    step_wire_gradient(self.s_start, dsdx, step_row, if copy_mode { 128 } else { 32 }),
                    step_wire_gradient(self.t_start, dtdy, step_col, 32),
                ),
                None => (
                    step_axis(self.s_start, self.s_end, step_row, self.endpoint_spans().1),
                    step_axis(self.t_start, self.t_end, step_col, self.endpoint_spans().0),
                ),
            }
        } else {
            (self.s_at(column), self.t_at(row))
        }
    }

    pub(in crate::targets) fn lod_selection_at(
        self,
        lod: TexrectLod,
        column: u32,
        row: u32,
        (s, t): (i16, i16),
    ) -> ([usize; 2], LodFraction) {
        let dx = self.coordinates_at(column + 1, row);
        let dy = self.coordinates_at(column, row + 1);
        let (next_s, next_t) = if self.flipped_axes {
            (dy.0, dx.1)
        } else {
            (dx.0, dy.1)
        };
        // Recover signed steps across the modular S10.5 register boundary.
        lod.select(
            i32::from(next_s.wrapping_sub(s)),
            i32::from(next_t.wrapping_sub(t)),
        )
    }

    #[cfg(test)]
    pub(super) fn lod_offsets_at(
        self,
        lod: TexrectLod,
        column: u32,
        row: u32,
        st: (i16, i16),
    ) -> [usize; 2] {
        self.lod_selection_at(lod, column, row, st).0
    }

    pub(in crate::targets) fn active_tiles(
        self,
        tiles: TexrectTileBindings,
        usage: CombinerTileUsage,
        mode: OtherMode,
        shading: TexrectShading,
    ) -> Result<(TexrectTileBindings, TexrectSampling, TexrectLodFraction), TexrectExecutionError> {
        let (offsets, sampling, lod_fraction) = match CombinerProgramCycles::from_cycle_type(mode.cycle_type()) {
            Some(cycles) => {
                let reads_fraction = shading.reads_lod_fraction(cycles);
                if uses_lod(mode, shading, cycles) && (usage.needs_any() || reads_fraction) {
                    let lod = TexrectLod::try_new(mode, shading.prim_lod())?;
                    let (_, _, ds, dt, s_div, t_div, _) = self.gpu_step_params();
                    let (invariant_offsets, invariant_fraction) =
                        lod.invariant_selection(ds, dt, s_div, t_div, reads_fraction);
                    let (offsets, sampling) = if usage.needs_any() {
                        match invariant_offsets {
                            Some(pair) => (pair, TexrectSampling::Fixed),
                            None => ([0, 1], TexrectSampling::VariableDetail { lod, usage }),
                        }
                    } else {
                        ([0, 1], TexrectSampling::Fixed)
                    };
                    let lod_fraction = if !reads_fraction {
                        TexrectLodFraction::Constant(0.0)
                    } else if let Some(frac) = invariant_fraction {
                        TexrectLodFraction::Constant(frac.combiner_input())
                    } else {
                        TexrectLodFraction::PerPixel(lod)
                    };
                    (offsets, sampling, lod_fraction)
                } else {
                    ([0, 1], TexrectSampling::Fixed, TexrectLodFraction::Constant(0.0))
                }
            }
            None => ([0, 1], TexrectSampling::Fixed, TexrectLodFraction::Constant(0.0)),
        };
        let candidates = [tiles.tile0, tiles.tile1];
        let bind = |slot: usize| candidates[slot].unwrap_or_else(TexrectTileBinding::power_on);
        let active = TexrectTileBindings::new(
            usage.needs_tile0().then(|| bind(offsets[0])),
            (usage.needs_tile1() || sampling != TexrectSampling::Fixed).then(|| bind(offsets[1])),
        );
        Ok((active, sampling, lod_fraction))
    }

    /// Integer stepping parameters `(s_start, t_start, s_delta, t_delta, s_div, t_div, flipped_axes)`
    /// for GPU compute `TextureRectangle` rasterization matching `coordinates_at` bit-for-bit.
    pub(crate) fn gpu_step_params(self) -> (i32, i32, i32, i32, u32, u32, bool) {
        match self.wire_gradients {
            Some((dsdx, dtdy, copy_mode)) => (
                self.s_start,
                self.t_start,
                i32::from(dsdx),
                i32::from(dtdy),
                if copy_mode { 128 } else { 32 },
                32,
                self.flipped_axes,
            ),
            None => {
                let (width, height) = self.endpoint_spans();
                let (s_span, t_span) = if self.flipped_axes {
                    (height, width)
                } else {
                    (width, height)
                };
                (
                    self.s_start,
                    self.t_start,
                    self.s_end - self.s_start,
                    self.t_end - self.t_start,
                    s_span,
                    t_span,
                    self.flipped_axes,
                )
            }
        }
    }
}

fn step_wire_gradient(start: i32, gradient: i16, index: u32, divisor: i64) -> i16 {
    let stepped = (i64::from(gradient) * i64::from(index)).div_euclid(divisor);
    (i64::from(start) + stepped) as i16
}

fn step_axis(start: i32, end: i32, index: u32, span: u32) -> i16 {
    debug_assert!(span > 0, "an empty span is refused before this point");
    let delta = i64::from(end) - i64::from(start);
    let stepped = (delta * i64::from(index)).div_euclid(i64::from(span));
    (i64::from(start) + stepped) as i16
}

/// The RDP's latched scissor rectangle (`G_SETSCISSOR`, opcode `0x2d`), in
/// the **quarter-pixel (10.2 fixed-point) wire units the command carries**.
///
/// ## Why quarter-pixels and not pixels
///
/// Public libultra's `gDPSetScissor` macro encodes each coordinate multiplied
/// by four into one of four twelve-bit fields
/// (`ultra64/gbi.h:4794-4804`),
/// while `gDPSetScissorFrac` places already-fractional values in those same
/// fields (`:4807-4817`). The command therefore carries all four bounds in
/// quarter-pixel units.
///
/// Storing pixels here instead would have to round at latch time, before the
/// comparison hardware performs, and a sub-pixel scissor edge would then clip
/// the wrong column.
///
/// Field modes select even (2) or odd (3) absolute framebuffer rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdpScissorRect {
    upper_left_x: u16,
    upper_left_y: u16,
    lower_right_x: u16,
    lower_right_y: u16,
    mode: u8,
}

fn64_runtime::state_struct!(RdpScissorRect {
    upper_left_x, upper_left_y, lower_right_x, lower_right_y, mode,
});

impl RdpScissorRect {
    /// Latches one decoded `G_SETSCISSOR`, in the quarter-pixel units the
    /// wire carries. No rounding, no reordering: the RDP latches whatever
    /// four values arrive, including a reversed or empty rect, and the
    /// *clip* -- not the latch -- is where an empty result becomes visible.
    pub const fn from_wire_quarter_pixels(
        mode: u8,
        upper_left_x: u16,
        upper_left_y: u16,
        lower_right_x: u16,
        lower_right_y: u16,
    ) -> Self {
        Self {
            upper_left_x,
            upper_left_y,
            lower_right_x,
            lower_right_y,
            mode,
        }
    }

    pub const fn mode(self) -> u8 {
        self.mode
    }

    pub const fn upper_left_x(self) -> u16 {
        self.upper_left_x
    }

    pub const fn upper_left_y(self) -> u16 {
        self.upper_left_y
    }

    pub const fn lower_right_x(self) -> u16 {
        self.lower_right_x
    }

    pub const fn lower_right_y(self) -> u16 {
        self.lower_right_y
    }

    pub(crate) const fn line_enabled(self, y: u32) -> bool {
        self.mode & 2 == 0 || y % 2 == (self.mode & 1) as u32
    }

    // Conservative outer limits for extent discovery. Rectangle draws
    // instead use the cycle-specific sample positions below.
    const fn quarter_to_pixel_ceil(quarter: u16) -> u32 {
        (quarter as u32).div_ceil(4)
    }

    /// First admitted pixel column, inclusive.
    pub const fn first_column(self) -> u32 {
        Self::quarter_to_pixel_ceil(self.upper_left_x)
    }

    /// One past the last admitted pixel column.
    pub const fn column_limit(self) -> u32 {
        Self::quarter_to_pixel_ceil(self.lower_right_x)
    }

    /// First admitted pixel row, inclusive.
    pub const fn first_row(self) -> u32 {
        Self::quarter_to_pixel_ceil(self.upper_left_y)
    }

    /// One past the last admitted pixel row.
    pub const fn row_limit(self) -> u32 {
        Self::quarter_to_pixel_ceil(self.lower_right_y)
    }

    /// Cycle-aware half-open pixel bounds `(left, top, right, bottom)` matching
    /// `fn64-render-reference/src/raster/draw.rs`:
    /// - `Copy` (`draw.rs:368-375`): floor (`raw >> 2`) on all four edges.
    /// - `OneCycle` / `TwoCycle` (`draw.rs:450-458`): pixel-center
    ///   `(edge - 0.5).ceil()` = `(raw + 1) >> 2` on all four edges.
    /// - Fill uses the same pixel centres as combined cycles for the scissor.
    pub(crate) const fn pixel_bounds_for_cycle(
        self,
        cycle_type: CycleType,
    ) -> (u32, u32, u32, u32) {
        match cycle_type {
            CycleType::Copy => (
                (self.upper_left_x as u32) >> 2,
                (self.upper_left_y as u32) >> 2,
                (self.lower_right_x as u32) >> 2,
                (self.lower_right_y as u32) >> 2,
            ),
            CycleType::OneCycle | CycleType::TwoCycle | CycleType::Fill => (
                (self.upper_left_x as u32 + 1) >> 2,
                (self.upper_left_y as u32 + 1) >> 2,
                (self.lower_right_x as u32 + 1) >> 2,
                (self.lower_right_y as u32 + 1) >> 2,
            ),
        }
    }
}

/// The result of clipping one texrect's rasterized extent against the
/// scissor and the colour target, expressed as offsets **into the
/// rectangle's own span** so the texture-coordinate ramp stays anchored at
/// the unclipped origin.
///
/// MIT RT64's `RDP::drawRect` (`hle/rt64_rdp.cpp:1214-1296`) keeps the
/// command's texture endpoints separate from the scissor intersection.
/// Rebasing S/T at the clipped edge would slide the texture by the
/// discarded columns or rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClippedTexrectExtent {
    pub(super) first_column: u32,
    pub(super) column_limit: u32,
    pub(super) first_row: u32,
    pub(super) row_limit: u32,
    pub(in crate::targets) row_step: u32,
}

impl ClippedTexrectExtent {
    pub(in crate::targets) const fn first_column(self) -> u32 {
        self.first_column
    }

    pub(in crate::targets) const fn column_limit(self) -> u32 {
        self.column_limit
    }

    pub(in crate::targets) const fn first_row(self) -> u32 {
        self.first_row
    }

    pub(in crate::targets) const fn row_limit(self) -> u32 {
        self.row_limit
    }

    /// Column offsets, relative to the rectangle's own left edge.
    #[cfg(test)]
    pub const fn columns(self) -> core::ops::Range<u32> {
        self.first_column..self.column_limit
    }

    /// Row offsets, relative to the rectangle's own top edge.
    #[cfg(test)]
    pub const fn rows(self) -> core::ops::Range<u32> {
        self.first_row..self.row_limit
    }
}

/// Non-empty half-open surviving screen-pixel bounds `[left, right) x [top, bottom)`.
///
/// Constructed by [`clip_texrect_pixel_bounds_for_cycle`], so `left < right` and
/// `top < bottom` hold by construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClippedPixelBounds {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
    row_step: u32,
}

impl ClippedPixelBounds {
    /// Keep only enabled rows with a resident first pixel. The last run
    /// can still be shorter than its raster width.
    pub(crate) fn resident(self, width: u32, pixels: u32) -> crate::targets::PrimitiveClip<Self> {
        let rows = pixels.saturating_sub(self.left).div_ceil(width);
        let bottom = self.bottom.min(rows);
        if bottom <= self.top {
            return crate::targets::PrimitiveClip::Empty;
        }
        let last = bottom - 1;
        let bottom = last - (last - self.top) % self.row_step + 1;
        crate::targets::PrimitiveClip::Visible(Self { bottom, ..self })
    }

    pub(crate) const fn row_step(self) -> u32 {
        self.row_step
    }

    pub(crate) fn write_count(self, width: u32) -> usize {
        if self.row_step == 1 && self.left == 0 && self.right == width {
            1
        } else {
            (self.bottom - self.top).div_ceil(self.row_step) as usize
        }
    }

    pub(crate) const fn left(self) -> u32 {
        self.left
    }

    pub(crate) const fn top(self) -> u32 {
        self.top
    }

    pub(crate) const fn right(self) -> u32 {
        self.right
    }

    pub(crate) const fn bottom(self) -> u32 {
        self.bottom
    }
}

/// Intersects a half-open screen-pixel rectangle (`columns` x `rows`) against
/// an optional latched [`RdpScissorRect`] and a `(extent_width, extent_height)`
/// target extent.
///
/// Shared by fill and texrect planning and execution. Both vertical
/// endpoints address enabled rows (the bottom is stored exclusive).
pub(crate) fn clip_texrect_pixel_bounds_for_cycle(
    columns: core::ops::Range<u32>,
    rows: core::ops::Range<u32>,
    scissor: Option<RdpScissorRect>,
    extent_width: u32,
    extent_height: u32,
    cycle_type: CycleType,
) -> crate::targets::PrimitiveClip<ClippedPixelBounds> {
    let (scissor_left, scissor_top, scissor_right, scissor_bottom) = match scissor {
        Some(scissor) => scissor.pixel_bounds_for_cycle(cycle_type),
        None => (0, 0, extent_width, extent_height),
    };
    let first_x = columns.start.max(scissor_left);
    let limit_x = columns.end.min(scissor_right).min(extent_width);
    let first_y = rows.start.max(scissor_top);
    let limit_y = rows.end.min(scissor_bottom).min(extent_height);
    if first_x >= limit_x || first_y >= limit_y {
        return crate::targets::PrimitiveClip::Empty;
    }
    // Clip the endpoints before checking the last resident row. A disabled
    // row beyond RDRAM cannot make an otherwise backed draw invalid.
    let mut top = first_y;
    let mut bottom = limit_y;
    let mut row_step = 1;
    if let Some(rect) = scissor.filter(|s| s.mode() & 2 != 0) {
        top += u32::from(!rect.line_enabled(top));
        bottom -= u32::from(!rect.line_enabled(bottom - 1));
        if top >= bottom {
            return crate::targets::PrimitiveClip::Empty;
        }
        row_step = 2;
    }
    crate::targets::PrimitiveClip::Visible(ClippedPixelBounds {
        left: first_x,
        top,
        right: limit_x,
        bottom,
        row_step,
    })
}

#[cfg(test)]
pub(crate) fn clip_texrect_pixel_bounds(
    columns: core::ops::Range<u32>,
    rows: core::ops::Range<u32>,
    scissor: Option<RdpScissorRect>,
    extent_width: u32,
    extent_height: u32,
) -> crate::targets::PrimitiveClip<ClippedPixelBounds> {
    clip_texrect_pixel_bounds_for_cycle(
        columns,
        rows,
        scissor,
        extent_width,
        extent_height,
        CycleType::Fill,
    )
}

/// Clips `draw`'s rasterized extent against `scissor` and then against the
/// colour target's extent, returning the surviving sub-span as offsets into
/// the rectangle.
///
/// ## Precedence: the scissor is the authority, the target is a second bound
///
/// Both are applied, and neither substitutes for the other. Pinned RT64
/// intersects its scissor rectangle with the draw rectangle before recording
/// the surviving colour/depth extent
/// (`rt64/src/hle/rt64_rdp.cpp:1214-1223`),
/// so a tighter scissor suppresses pixels the draw rectangle otherwise covers.
/// Separately, no span may name
/// memory outside the target, which is this executor's own invariant and not
/// a hardware one: the RDP would happily scribble past the end of a
/// colour image, but fn64's target is a sized buffer and a write past it is
/// a defect, not content. Intersecting both is therefore strictly narrower
/// than either.
///
/// ## Empty intersection
///
/// Delegates to [`clip_texrect_pixel_bounds`] and returns
/// [`crate::targets::PrimitiveClip::Empty`] when no column or row survives
/// (valid 0-pixel draw on hardware and in `fn64-render-reference`).
pub(crate) fn clip_texrect_extent_for_cycle(
    draw: TexrectDraw,
    scissor: Option<RdpScissorRect>,
    extent_width: u32,
    extent_height: u32,
    cycle_type: CycleType,
) -> crate::targets::PrimitiveClip<ClippedTexrectExtent> {
    let crate::targets::PrimitiveClip::Visible(bounds) = clip_texrect_pixel_bounds_for_cycle(
        draw.left()..draw.right(),
        draw.top()..draw.bottom(),
        scissor,
        extent_width,
        extent_height,
        cycle_type,
    ) else {
        return crate::targets::PrimitiveClip::Empty;
    };
    crate::targets::PrimitiveClip::Visible(ClippedTexrectExtent {
        first_column: bounds.left() - draw.left(),
        column_limit: bounds.right() - draw.left(),
        first_row: bounds.top() - draw.top(),
        row_limit: bounds.bottom() - draw.top(),
        row_step: bounds.row_step(),
    })
}

#[cfg(test)]
pub(crate) fn clip_texrect_extent(
    draw: TexrectDraw,
    scissor: Option<RdpScissorRect>,
    extent_width: u32,
    extent_height: u32,
) -> crate::targets::PrimitiveClip<ClippedTexrectExtent> {
    clip_texrect_extent_for_cycle(draw, scissor, extent_width, extent_height, CycleType::Fill)
}

/// Which texture axis a texrect diagnostic names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TexrectAxis {
    S,
    T,
}

impl core::fmt::Display for TexrectAxis {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::S => formatter.write_str("S"),
            Self::T => formatter.write_str("T"),
        }
    }
}

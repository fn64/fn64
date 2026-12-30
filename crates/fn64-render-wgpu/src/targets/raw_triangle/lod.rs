//! Per-pixel texture LOD for raw RDP triangles.
//!
//! A port of paraLLEl-RDP's integer LOD stage (MIT, `parallel-rdp-standalone`
//! commit `388d70f5`, `parallel-rdp/shaders/`):
//!
//! - `interpolation.h` `interpolate_stz`: the pixel's own S/T/W plus the
//!   neighbour one span step away (`dstzw_dx & ~0x1f`, towards the span
//!   walk's direction) and one scanline down (`dstzw_dy & ~0x7fff`), each
//!   shifted `>> 16` and divided by `perspective.h` `perspective_divide`.
//! - `texture.h` `compute_lod_2cycle`: `max_d` from the two neighbour deltas
//!   with the `x ^= x >> 31` near-absolute value, the magnify / distant /
//!   mid-level split, `lod_frac = ((max_d << 3) >> mip_base) & 0xff`, and the
//!   tile pair under `tex_lod_en`.
//! - `shading.h`: `tile0 = setup_tile & 7`, `max_level = setup_tile >> 3`
//!   (the triangle command's word-0 bits 21:16), `min_lod` from
//!   `SetPrimColor`'s min-level field, and `interpolation_direction = flip ?
//!   1 : -1` from word-0 bit 23.
//! - `rdp_renderer.cpp` `deduce_static_texture_state`: LOD runs only when
//!   `tex_lod_en` is set or a two-cycle combiner reads `LOD_FRACTION`
//!   (`combiner_uses_lod_frac` is false in one-cycle mode, so a one-cycle
//!   `LOD_FRACTION` read without `tex_lod_en` reads an uninitialized value).
//!   `lod_frac` is computed whenever LOD runs, whether or not a texel is
//!   sampled, so a program reading `LOD_FRACTION` and no texel still gets it.
//!   This stage skips only a program that reads neither a texel nor
//!   `LOD_FRACTION`: nothing observes the LOD there, so the output is the
//!   same and the draw keeps its non-LOD route (including the GPU raster).
//! - Sharpen (`G_TD_SHARPEN`) and detail (`G_TD_DETAIL`) follow
//!   `compute_lod_2cycle` bit for bit: the magnify fraction
//!   `(max(min_lod, max_d) << 3) - (sharpen ? 0x100 : 0)`, the mid-level
//!   fraction kept when distant, and detail's tile offsets. Encoding 3 (both
//!   bits, reserved by the Programming Manual) is refused by name.
//! - `combiner.h` `combiner_equation` sign-extends the multiplier to nine
//!   bits, so sharpen's negative `lod_frac` (`-0x100..=-8`) multiplies as a
//!   signed value. [`LodFraction::combiner_input`] keeps the sign.
//!
//! The LOD stage computes its S/T through paraLLEl's integer `tcdiv`. The
//! texel *sample* coordinate still comes from
//! [`triangle_span::texture_coordinates_s10_5`]'s float divide, unchanged.
//! The two agree to within the LUT's rounding. They are not bit-identical,
//! and this module makes no claim that they are.

use crate::raw_dpc::{triangle_span, RawTriangle};
use crate::state::PrimLod;
use crate::tmem::{
    BoundPreparedTextureSampler, PointSampleCoordinates, PointSampleRequest,
    PreparedTextureSampler, TextureSampleError, TileIndex, TmemFirstRowParity,
};
use crate::{OtherMode, TextureFilter, TextureLutMode, TmemByteSource};

use super::super::fragment::{
    CombinerProgramCycles, CombinerTileUsage, TexrectExecutionError, TexrectShading,
    TexrectTileBinding,
};

/// `G_MDSFT_TEXTLOD`, other-mode high bit 16.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LodTileSelection {
    /// `G_TL_TILE`: the triangle's own tile and the next one, every pixel.
    Tile,
    /// `G_TL_LOD`: the tile pair moves with the per-pixel LOD.
    Lod,
}

/// `G_MDSFT_TEXTDETAIL`, other-mode high bits 17:18, as paraLLEl reads it:
/// bit 17 enables sharpen and bit 18 enables detail, independently
/// (`rdp_device.cpp` `op_set_other_modes`). Encoding 3 sets both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureDetail {
    Clamp,
    Sharpen,
    Detail,
    SharpenAndDetail,
}

impl TextureDetail {
    const fn from_field(field: u8) -> Self {
        match field & 3 {
            0 => Self::Clamp,
            1 => Self::Sharpen,
            2 => Self::Detail,
            _ => Self::SharpenAndDetail,
        }
    }

    const fn sharpen(self) -> bool {
        matches!(self, Self::Sharpen | Self::SharpenAndDetail)
    }

    const fn detail(self) -> bool {
        matches!(self, Self::Detail | Self::SharpenAndDetail)
    }
}

/// The two other-mode LOD fields, parsed once at the `OtherMode` boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureLodMode {
    tiles: LodTileSelection,
    detail: TextureDetail,
}

impl TextureLodMode {
    #[cfg(test)]
    pub const fn new(tiles: LodTileSelection, detail: TextureDetail) -> Self {
        Self { tiles, detail }
    }

    pub const fn from_other_mode(other_mode: OtherMode) -> Self {
        Self {
            tiles: if other_mode.texture_lod() {
                LodTileSelection::Lod
            } else {
                LodTileSelection::Tile
            },
            detail: TextureDetail::from_field(other_mode.texture_detail()),
        }
    }
}

/// The triangle command's three-bit max-level field (word 0 bits 21:19).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxLevel(u8);

impl MaxLevel {
    #[cfg(test)]
    pub fn try_new(level: u8) -> Result<Self, &'static str> {
        (level < 8)
            .then_some(Self(level))
            .ok_or("triangle max level is a three-bit field")
    }

    pub(crate) const fn of_triangle(triangle: &RawTriangle) -> Self {
        Self(triangle.level() & 7)
    }
}

/// `SetPrimColor`'s five-bit minimum level (word 0 bits 12:8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MinLod(u8);

impl MinLod {
    #[cfg(test)]
    pub fn try_new(level: u8) -> Result<Self, &'static str> {
        (level < 32)
            .then_some(Self(level))
            .ok_or("SetPrimColor min level is a five-bit field")
    }

    pub(crate) const fn from_prim_lod(lod: PrimLod) -> Self {
        Self(lod.lod_min() & 0x1f)
    }
}

/// paraLLEl's `i16 lod_frac`: `0..=0xff`, except under sharpen
/// magnification, where it is `(max(min_lod, max_d) << 3) - 0x100`, i.e.
/// `-0x100..=-8`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LodFraction(i16);

impl LodFraction {
    /// The combiner's `LOD_FRACTION` input. paraLLEl's `combiner_equation`
    /// sign-extends the multiplier to nine bits and shifts the product
    /// `>> 8`, so the float combiner reads the signed `raw / 256`, the same
    /// scale `PrimLod` uses. Every value this stage produces already fits
    /// nine signed bits, so the sign extension changes none of them.
    pub fn combiner_input(self) -> f32 {
        f32::from(self.0) / 256.0
    }
}

/// Which neighbour the span walker reaches after this pixel. paraLLEl's
/// `flip` is word-0 bit 23, which this crate calls `right_major`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpanStep {
    Rightward,
    Leftward,
}

impl SpanStep {
    const fn of_triangle(triangle: &RawTriangle) -> Self {
        if triangle.right_major() {
            Self::Rightward
        } else {
            Self::Leftward
        }
    }

    const fn sign(self) -> i32 {
        match self {
            Self::Rightward => 1,
            Self::Leftward => -1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TexelDivide {
    Perspective,
    Affine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PerspectiveOverflow {
    InRange,
    Overflowed,
}

/// The pixel's S/T and its two neighbours', in paraLLEl's 17-bit S10.5.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LodTexelCoordinates {
    st: [i32; 2],
    st_dx: [i32; 2],
    st_dy: [i32; 2],
    overflow: PerspectiveOverflow,
}

impl LodTexelCoordinates {
    #[cfg(test)]
    pub(crate) const fn in_range(st: [i32; 2], st_dx: [i32; 2], st_dy: [i32; 2]) -> Self {
        Self {
            st,
            st_dx,
            st_dy,
            overflow: PerspectiveOverflow::InRange,
        }
    }

    #[cfg(test)]
    pub(crate) const fn overflowed() -> Self {
        Self {
            st: [0; 2],
            st_dx: [0; 2],
            st_dy: [0; 2],
            overflow: PerspectiveOverflow::Overflowed,
        }
    }
}

/// One pixel's LOD result: the tiles `TEXEL0` and `TEXEL1` sample and the
/// `LOD_FRACTION` combiner input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LodSelection {
    pub(crate) tile0: TileIndex,
    pub(crate) tile1: TileIndex,
    pub(crate) fraction: LodFraction,
}

/// `perspective.h` `perspective_table`: `(rcp base, slope * 4)`.
const PERSPECTIVE_TABLE: [(i32, i32); 64] = [
    (0x4000, -252 * 4),
    (0x3f04, -244 * 4),
    (0x3e10, -238 * 4),
    (0x3d22, -230 * 4),
    (0x3c3c, -223 * 4),
    (0x3b5d, -218 * 4),
    (0x3a83, -210 * 4),
    (0x39b1, -205 * 4),
    (0x38e4, -200 * 4),
    (0x381c, -194 * 4),
    (0x375a, -189 * 4),
    (0x369d, -184 * 4),
    (0x35e5, -179 * 4),
    (0x3532, -175 * 4),
    (0x3483, -170 * 4),
    (0x33d9, -166 * 4),
    (0x3333, -162 * 4),
    (0x3291, -157 * 4),
    (0x31f4, -155 * 4),
    (0x3159, -150 * 4),
    (0x30c3, -147 * 4),
    (0x3030, -143 * 4),
    (0x2fa1, -140 * 4),
    (0x2f15, -137 * 4),
    (0x2e8c, -134 * 4),
    (0x2e06, -131 * 4),
    (0x2d83, -128 * 4),
    (0x2d03, -125 * 4),
    (0x2c86, -123 * 4),
    (0x2c0b, -120 * 4),
    (0x2b93, -117 * 4),
    (0x2b1e, -115 * 4),
    (0x2aab, -113 * 4),
    (0x2a3a, -110 * 4),
    (0x29cc, -108 * 4),
    (0x2960, -106 * 4),
    (0x28f6, -104 * 4),
    (0x288e, -102 * 4),
    (0x2828, -100 * 4),
    (0x27c4, -98 * 4),
    (0x2762, -96 * 4),
    (0x2702, -94 * 4),
    (0x26a4, -92 * 4),
    (0x2648, -91 * 4),
    (0x25ed, -89 * 4),
    (0x2594, -87 * 4),
    (0x253d, -86 * 4),
    (0x24e7, -85 * 4),
    (0x2492, -83 * 4),
    (0x243f, -81 * 4),
    (0x23ee, -80 * 4),
    (0x239e, -79 * 4),
    (0x234f, -77 * 4),
    (0x2302, -76 * 4),
    (0x22b6, -74 * 4),
    (0x226c, -74 * 4),
    (0x2222, -72 * 4),
    (0x21da, -71 * 4),
    (0x2193, -70 * 4),
    (0x214d, -69 * 4),
    (0x2108, -67 * 4),
    (0x20c5, -67 * 4),
    (0x2082, -65 * 4),
    (0x2041, -65 * 4),
];

/// GLSL `findMSB` for a non-negative `int`: `-1` for zero.
const fn find_msb(value: i32) -> i32 {
    if value == 0 {
        -1
    } else {
        31 - value.leading_zeros() as i32
    }
}

/// `perspective.h` `perspective_get_lut`, for `w` already masked to 15 bits.
fn perspective_lut(w: i32) -> (i32, i32) {
    let shift = (14 - find_msb(w)).min(14);
    let normout = (w << shift) & 0x3fff;
    let wnorm = normout & 0xff;
    let (base, slope) = PERSPECTIVE_TABLE[(normout >> 8) as usize];
    (((slope * wnorm) >> 10) + base, shift)
}

/// `perspective.h` `perspective_divide`: s16 S/T over s1.15 W, returned in
/// the 17-bit range the LOD stage consumes.
fn perspective_divide(stw: [i32; 3], overflow: &mut PerspectiveOverflow) -> [i32; 2] {
    let w_carry = stw[2] <= 0;
    let (rcp, shift) = perspective_lut(stw[2] & 0x7fff);
    let mut prod = [stw[0].wrapping_mul(rcp), stw[1].wrapping_mul(rcp)];
    let temp_mask = ((1i32 << 30) - 1) & ((1i32 << 29) >> shift).wrapping_neg();
    let out_of_bounds = prod.map(|value| value & temp_mask);
    let mut temp = if shift != 14 {
        prod = prod.map(|value| value >> (13 - shift));
        prod
    } else {
        prod.map(|value| value.wrapping_shl(1))
    };
    for axis in 0..2 {
        let bounds = out_of_bounds[axis];
        if bounds != 0 && bounds != temp_mask {
            temp[axis] = if prod[axis] & (1 << 29) == 0 {
                0x7fff
            } else {
                -0x8000
            };
            *overflow = PerspectiveOverflow::Overflowed;
        }
    }
    if w_carry {
        temp = [0x7fff; 2];
        *overflow = PerspectiveOverflow::Overflowed;
    }
    temp.map(|value| value.clamp(-0x10000, 0xffff))
}

/// `interpolation.h` `interpolate_stz`'s S/T half at `SCALING_FACTOR == 1`.
///
/// `stw` is the pixel's span-latched S/T/W (the same values the sampler's
/// coordinate comes from); `planes` supplies the X and Y steps.
fn lod_texel_coordinates(
    stw: [i64; 3],
    planes: &[triangle_span::AttributePlane; 3],
    step: SpanStep,
    divide: TexelDivide,
) -> LodTexelCoordinates {
    let stw = stw.map(|value| value as i32);
    let stw_dx: [i32; 3] = core::array::from_fn(|component| {
        stw[component].wrapping_add(step.sign().wrapping_mul(planes[component].dx & !0x1f))
    });
    let stw_dy: [i32; 3] = core::array::from_fn(|component| {
        stw[component].wrapping_add(planes[component].dy & !0x7fff)
    });
    let high = |values: [i32; 3]| values.map(|value| value >> 16);
    match divide {
        TexelDivide::Perspective => {
            let mut overflow = PerspectiveOverflow::InRange;
            let st = perspective_divide(high(stw), &mut overflow);
            let st_dx = perspective_divide(high(stw_dx), &mut overflow);
            let st_dy = perspective_divide(high(stw_dy), &mut overflow);
            LodTexelCoordinates {
                st,
                st_dx,
                st_dy,
                overflow,
            }
        }
        TexelDivide::Affine => {
            let st = |values: [i32; 3]| [values[0] >> 16, values[1] >> 16];
            LodTexelCoordinates {
                st: st(stw),
                st_dx: st(stw_dx),
                st_dy: st(stw_dy),
                overflow: PerspectiveOverflow::InRange,
            }
        }
    }
}

/// `texture.h` `compute_lod_2cycle`, every branch, bit for bit.
pub(crate) fn compute_lod(
    base_tile: TileIndex,
    max_level: MaxLevel,
    min_lod: MinLod,
    coordinates: LodTexelCoordinates,
    mode: TextureLodMode,
) -> LodSelection {
    let sharpen = mode.detail.sharpen();
    let detail = mode.detail.detail();
    let max_level = i32::from(max_level.0);
    let mut magnify = false;
    let distant;
    let mut tile_offset = 0i32;
    let lod_frac: i32 = if coordinates.overflow == PerspectiveOverflow::Overflowed {
        distant = true;
        0xff
    } else {
        // "Kinda abs, except it's 1 less than expected if negative."
        let near_abs = |delta: i32| delta ^ (delta >> 31);
        let delta = |neighbour: [i32; 2], axis: usize| {
            near_abs(neighbour[axis].wrapping_sub(coordinates.st[axis]))
        };
        let max_d = delta(coordinates.st_dx, 0)
            .max(delta(coordinates.st_dy, 0))
            .max(delta(coordinates.st_dx, 1).max(delta(coordinates.st_dy, 1)));
        if max_d >= 0x4000 {
            distant = true;
            tile_offset = max_level;
            0xff
        } else if max_d < 32 {
            distant = max_level == 0;
            magnify = true;
            if !sharpen && !detail {
                if distant {
                    0xff
                } else {
                    0
                }
            } else {
                (i32::from(min_lod.0).max(max_d) << 3) + if sharpen { -0x100 } else { 0 }
            }
        } else {
            let mip_base = find_msb(max_d >> 5).max(0);
            distant = mip_base >= max_level;
            if distant && !sharpen && !detail {
                0xff
            } else {
                tile_offset = mip_base;
                ((max_d << 3) >> mip_base) & 0xff
            }
        }
    };

    let tile = |offset: i32| base_tile.wrapping_add((offset & 7) as u8);
    let (tile0, tile1) = match mode.tiles {
        LodTileSelection::Tile => (0, 1),
        LodTileSelection::Lod => {
            if distant {
                tile_offset = max_level;
            }
            if !detail {
                let tile0 = tile_offset;
                let tile1 = if distant || (!sharpen && magnify) {
                    tile0
                } else {
                    tile0 + 1
                };
                (tile0, tile1)
            } else {
                let tile1 = tile_offset + if distant || magnify { 1 } else { 2 };
                let tile0 = tile_offset + if magnify { 0 } else { 1 };
                (tile0, tile1)
            }
        }
    };
    LodSelection {
        tile0: tile(tile0),
        tile1: tile(tile1),
        fraction: LodFraction(lod_frac as i16),
    }
}

/// Rectangles carry the primitive tile but no max-level field (see the
/// reference decoder's G_TEXRECT in gbi/stream.rs). At level zero the
/// only possible offsets are 0 and 1, even with detail enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TexrectLod {
    mode: TextureLodMode,
    min_lod: MinLod,
}

impl TexrectLod {
    pub(crate) fn try_new(
        other_mode: OtherMode,
        prim_lod: PrimLod,
    ) -> Result<Self, TexrectExecutionError> {
        let mode = TextureLodMode::from_other_mode(other_mode);
        if mode.detail == TextureDetail::SharpenAndDetail {
            return Err(TexrectExecutionError::ReservedTextureDetail);
        }
        Ok(Self {
            mode,
            min_lod: MinLod::from_prim_lod(prim_lod),
        })
    }

    pub(crate) const fn detail_code(self) -> u32 {
        match self.mode.detail {
            TextureDetail::Clamp => 0,
            TextureDetail::Sharpen => 1,
            TextureDetail::Detail => 2,
            TextureDetail::SharpenAndDetail => 3,
        }
    }

    pub(crate) const fn min_lod(self) -> u32 {
        self.min_lod.0 as u32
    }

    /// Adjacent floors of an affine ramp differ by either floor(step)
    /// or ceil(step). Reports whether tile offsets and (when observed)
    /// `LOD_FRACTION` stay constant across every rounded step combination.
    pub(crate) fn invariant_selection(
        self,
        ds: i32,
        dt: i32,
        s_div: u32,
        t_div: u32,
        reads_fraction: bool,
    ) -> (Option<[usize; 2]>, Option<LodFraction>) {
        let steps = |delta: i32, div: u32| {
            let (delta, div) = (i64::from(delta), i64::from(div));
            let low = delta.div_euclid(div) as i32;
            [low, low + i32::from(delta.rem_euclid(div) != 0)]
        };
        let [s0, s1] = steps(ds, s_div);
        let [t0, t1] = steps(dt, t_div);
        let (pair0, frac0) = self.select(s0, t0);
        let mut same_pair = true;
        let mut same_frac = true;
        for (s, t) in [(s1, t0), (s0, t1), (s1, t1)] {
            if (s, t) != (s0, t0) {
                let (pair, frac) = self.select(s, t);
                same_pair &= pair == pair0;
                same_frac &= frac == frac0;
            }
        }
        (
            same_pair.then_some(pair0),
            (!reads_fraction || same_frac).then_some(frac0),
        )
    }

    pub(crate) fn select(self, ds: i32, dt: i32) -> ([usize; 2], LodFraction) {
        // Translating the current pixel to zero and transposing the axes
        // leave compute_lod's maximum signed magnitude unchanged.
        let selection = compute_lod(
            TileIndex::try_new(0).unwrap(),
            MaxLevel(0),
            self.min_lod,
            LodTexelCoordinates {
                st: [0, 0],
                st_dx: [ds, 0],
                st_dy: [0, dt],
                overflow: PerspectiveOverflow::InRange,
            },
            self.mode,
        );
        (
            [selection.tile0.array_index(), selection.tile1.array_index()],
            selection.fraction,
        )
    }

    #[cfg(test)]
    pub(crate) fn offsets(self, ds: i32, dt: i32) -> [usize; 2] {
        self.select(ds, dt).0
    }
}

/// The LOD stage for one admitted raw triangle: every per-triangle input
/// [`compute_lod`] needs, resolved once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LodStage {
    mode: TextureLodMode,
    base_tile: TileIndex,
    max_level: MaxLevel,
    min_lod: MinLod,
    step: SpanStep,
    divide: TexelDivide,
}

/// Whether paraLLEl runs `compute_lod_2cycle` for this primitive:
/// `uses_lod_frac || tex_lod_en`, where `uses_lod_frac` is a two-cycle
/// combiner reading `LOD_FRACTION` in either cycle.
pub(crate) fn uses_lod(
    other_mode: OtherMode,
    shading: TexrectShading,
    cycles: CombinerProgramCycles,
) -> bool {
    other_mode.texture_lod()
        || (cycles == CombinerProgramCycles::BothSlices && shading.reads_lod_fraction(cycles))
}

/// Whether the LOD stage has an observable effect: paraLLEl runs it
/// ([`uses_lod`]) and the program reads a texel or `LOD_FRACTION`. A
/// textured opcode drawn with `G_CC_SHADE` under a stale `G_TL_LOD` reads
/// neither, so it keeps its non-LOD route.
fn lod_stage_observable(
    other_mode: OtherMode,
    shading: TexrectShading,
    cycles: CombinerProgramCycles,
) -> bool {
    uses_lod(other_mode, shading, cycles)
        && (shading.tile_usage(cycles).needs_any() || shading.reads_lod_fraction(cycles))
}

/// Whether a raw triangle drawn under `other_mode` and `shading` runs the
/// per-pixel LOD stage. Lanes without the stage route such a triangle to
/// the CPU rasterizer rather than drawing it from the base tile.
///
/// An untextured triangle carries no S/T/W planes, so its texture derivatives
/// are zero (`docs/HARDWARE-AMBIGUITY.md` Entry 2). It still enters the LOD
/// stage whenever `uses_lod` holds and the combiner reads `LOD_FRACTION`
/// (e.g. a two-cycle combiner reading `LOD_FRACTION` without `tex_lod_en`).
pub(crate) fn triangle_runs_lod_stage(
    other_mode: OtherMode,
    triangle: &RawTriangle,
    shading: TexrectShading,
) -> bool {
    CombinerProgramCycles::from_cycle_type(other_mode.cycle_type()).is_some_and(|cycles| {
        if triangle.flags().textured() {
            lod_stage_observable(other_mode, shading, cycles)
        } else {
            uses_lod(other_mode, shading, cycles) && shading.reads_lod_fraction(cycles)
        }
    })
}

impl LodStage {
    /// `None` for a triangle paraLLEl runs without LOD, or one whose program
    /// cannot observe the LOD. An untextured triangle enters only when
    /// `uses_lod` holds and the combiner reads `LOD_FRACTION` (evaluating
    /// [`Self::select_untextured`] with zero S/T/W derivatives). The reserved
    /// detail encoding 3 is refused by name.
    pub(crate) fn try_admit(
        other_mode: OtherMode,
        triangle: &RawTriangle,
        shading: TexrectShading,
        cycles: CombinerProgramCycles,
    ) -> Result<Option<Self>, TexrectExecutionError> {
        let observable = if triangle.flags().textured() {
            lod_stage_observable(other_mode, shading, cycles)
        } else {
            uses_lod(other_mode, shading, cycles) && shading.reads_lod_fraction(cycles)
        };
        if !observable {
            return Ok(None);
        }
        let mode = TextureLodMode::from_other_mode(other_mode);
        if mode.detail == TextureDetail::SharpenAndDetail {
            return Err(TexrectExecutionError::ReservedTextureDetail);
        }
        Ok(Some(Self {
            mode,
            base_tile: triangle.tile(),
            max_level: MaxLevel::of_triangle(triangle),
            min_lod: MinLod::from_prim_lod(shading.prim_lod()),
            step: SpanStep::of_triangle(triangle),
            divide: if other_mode.texture_perspective() {
                TexelDivide::Perspective
            } else {
                TexelDivide::Affine
            },
        }))
    }

    pub(crate) fn select(
        self,
        stw: [i64; 3],
        planes: &[triangle_span::AttributePlane; 3],
    ) -> LodSelection {
        compute_lod(
            self.base_tile,
            self.max_level,
            self.min_lod,
            lod_texel_coordinates(stw, planes, self.step, self.divide),
            self.mode,
        )
    }

    /// Evaluates [`compute_lod`] for an untextured triangle whose absent S/T/W
    /// texture planes have zero coordinates and zero derivatives.
    pub(crate) fn select_untextured(self) -> LodSelection {
        compute_lod(
            self.base_tile,
            self.max_level,
            self.min_lod,
            LodTexelCoordinates {
                st: [0, 0],
                st_dx: [0, 0],
                st_dy: [0, 0],
                overflow: PerspectiveOverflow::InRange,
            },
            self.mode,
        )
    }

    /// The tiles [`Self::select`] can name. In `G_TL_LOD` clamp and sharpen
    /// modes a non-distant pixel's `tile1 = tile0 + 1` needs
    /// `mip_base < max_level`, so every selection stays within
    /// `base ..= base + max_level`; detail shifts both up one, reaching
    /// `base + max_level + 1`.
    fn reachable_tiles(self) -> impl Iterator<Item = TileIndex> {
        let count = match (self.mode.tiles, self.mode.detail.detail()) {
            (LodTileSelection::Tile, _) => 2,
            (LodTileSelection::Lod, false) => self.max_level.0 + 1,
            (LodTileSelection::Lod, true) => self.max_level.0 + 2,
        };
        (0..count).map(move |offset| self.base_tile.wrapping_add(offset))
    }
}

/// The tile descriptors current at one triangle's stream position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TriangleTileTable([Option<TexrectTileBinding>; 8]);

impl TriangleTileTable {
    pub(crate) fn with(mut self, index: TileIndex, binding: TexrectTileBinding) -> Self {
        self.0[index.array_index()] = Some(binding);
        self
    }

    pub(crate) fn get(&self, index: TileIndex) -> Option<TexrectTileBinding> {
        self.0[index.array_index()]
    }
}

#[derive(Clone, Copy)]
enum LodTileSampler {
    Unreachable,
    Invalid(TextureSampleError),
    /// `power_on` marks the all-zero tile bound for an index nothing
    /// defined; each pixel that selects it counts a `NeverWritten` diag.
    Ready(PreparedTextureSampler, TmemFirstRowParity, bool),
}

/// A [`LodStage`] plus a prepared sampler for every tile it can select.
///
/// A tile is refused, or counted as power-on state, only when a pixel
/// actually selects it, the same rule the hardware's sampler follows: a
/// chain entry no pixel reaches is never read.
#[derive(Clone, Copy)]
pub(crate) struct LodRaster {
    stage: LodStage,
    usage: CombinerTileUsage,
    samplers: [LodTileSampler; 8],
}

impl LodRaster {
    pub(crate) fn prepare(
        stage: LodStage,
        usage: CombinerTileUsage,
        tiles: &TriangleTileTable,
        lut_mode: TextureLutMode,
        filter: TextureFilter,
        first_row_parity: impl Fn(TexrectTileBinding) -> TmemFirstRowParity,
    ) -> Self {
        let mut samplers = [LodTileSampler::Unreachable; 8];
        // A program reading only `LOD_FRACTION` samples nothing.
        let sampled = usage.needs_any().then(|| stage.reachable_tiles());
        for index in sampled.into_iter().flatten() {
            let binding = tiles.get(index).unwrap_or_else(TexrectTileBinding::power_on);
            samplers[index.array_index()] = match PreparedTextureSampler::try_new(
                binding.descriptor(),
                binding.size(),
                lut_mode,
                filter,
            ) {
                Ok(sampler) => {
                    LodTileSampler::Ready(
                        sampler,
                        first_row_parity(binding),
                        binding.reads_power_on(),
                    )
                }
                Err(error) => LodTileSampler::Invalid(error),
            };
        }
        Self {
            stage,
            usage,
            samplers,
        }
    }

    /// Which of the selected pair the combiner reads.
    pub(crate) const fn usage(&self) -> CombinerTileUsage {
        self.usage
    }

    fn bind<'a, S: TmemByteSource + ?Sized>(&self, tmem: &'a S) -> BoundLodSamplers<'a, S> {
        BoundLodSamplers {
            samplers: self.samplers.map(|sampler| match sampler {
                LodTileSampler::Ready(prepared, parity, power_on) => {
                    BoundLodTile::Ready(Box::new(prepared.bind(tmem)), parity, power_on)
                }
                LodTileSampler::Invalid(error) => BoundLodTile::Invalid(error),
                LodTileSampler::Unreachable => BoundLodTile::Unbound,
            }),
        }
    }
}

/// A prepared [`LodRaster`] and the TMEM image its samplers read. Under the
/// LOD stage this is the triangle's only texel source: no base-tile binding
/// is resolved up front, so an unbound base tile is refused only by a pixel
/// that selects it.
pub(crate) struct LodInput<'a, S: TmemByteSource + ?Sized> {
    pub(crate) raster: LodRaster,
    pub(crate) tmem: &'a S,
}

impl<S: TmemByteSource + ?Sized> Clone for LodInput<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: TmemByteSource + ?Sized> Copy for LodInput<'_, S> {}

impl<'a, S: TmemByteSource + ?Sized> LodInput<'a, S> {
    pub(crate) fn bind(self) -> (LodStage, CombinerTileUsage, BoundLodSamplers<'a, S>) {
        (
            self.raster.stage,
            self.raster.usage,
            self.raster.bind(self.tmem),
        )
    }
}

enum BoundLodTile<'a, S: TmemByteSource + ?Sized> {
    Unbound,
    Invalid(TextureSampleError),
    Ready(Box<BoundPreparedTextureSampler<'a, S>>, TmemFirstRowParity, bool),
}

pub(crate) struct BoundLodSamplers<'a, S: TmemByteSource + ?Sized> {
    samplers: [BoundLodTile<'a, S>; 8],
}

impl<S: TmemByteSource + ?Sized> BoundLodSamplers<'_, S> {
    pub(crate) fn sample(
        &mut self,
        tile: TileIndex,
        coordinates: PointSampleCoordinates,
        column: u32,
        row: u32,
    ) -> Result<[u8; 4], TexrectExecutionError> {
        match &mut self.samplers[tile.array_index()] {
            BoundLodTile::Ready(sampler, parity, power_on) => {
                if *power_on {
                    fn64_diag::hit(fn64_diag::Kind::NeverWritten, "rdp.tile_unset");
                }
                sampler
                    .sample(PointSampleRequest::new(coordinates, *parity))
                    .map_err(|source| TexrectExecutionError::Sample {
                        column,
                        row,
                        source,
                    })
            }
            BoundLodTile::Invalid(source) => Err(TexrectExecutionError::Sample {
                column,
                row,
                source: *source,
            }),
            BoundLodTile::Unbound => {
                Err(TexrectExecutionError::UnboundLodTile { tile, column, row })
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/lod.rs"]
mod tests;

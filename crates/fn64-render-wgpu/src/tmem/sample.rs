//! Typed point addressing over committed physical TMEM.
//!
//! The public RDP tile sequence shifts an S10.5 coordinate, subtracts the
//! S10.2 tile origin, and applies clamp before mirror/mask addressing. This
//! module performs that integer-only point path and delegates every physical
//! byte, validity, format, and TLUT decision to [`super::read_committed_texel`].
//! First-row parity remains caller-owned: the available authorities do not
//! settle its derivation when load and render tiles differ.

use core::fmt;

use crate::{TextureFilter, TextureLutMode};

#[cfg(test)]
use super::read_texel;
#[cfg(test)]
use super::{read::DecodedPhysicalTexel, PhysicalTmemState};
use super::{
    AddressedTmemTexel, PhysicalTexelReadError, PreparedTexelReader, TileAddressMode,
    TileCoordinate, TileDescriptor, TileSize, TmemByteSource, TmemFirstRowParity,
};

const TEXEL_FRACTION_BITS: u32 = 5;
const TEXEL_FRACTION_SCALE: i64 = 1 << TEXEL_FRACTION_BITS;
const TILE_TO_TEXEL_FRACTION_SCALE: i64 = TEXEL_FRACTION_SCALE / 4;
// Each small triangle, and each parallel row band, binds a fresh sampler.
// Keep that short-lived zeroed state cache-local. The packed tag is injective
// over the complete addressed texel, while the value is only the RGBA result
// this private sampler returns; collision can only reread, never alias.
//
// `address_axis_texel` returns a column/row that always fits in 15 bits --
// mask <= 15 caps `low_mask` at 0x7fff and a clamped dimension is at most
// 1024 -- so one u32 packs `column | row << 15 | parity << 30`, plus one so
// the all-zero packing stays reserved as the empty sentinel. A texel above
// the limit bypasses the cache instead of risking a tag collision.
// Bilinear filtering touches two adjacent rows (`t0`, `t1`) across up to 64
// columns of a TMEM tile. Using 2 row bits (4 rows) x 6 column bits (64
// columns) = 256 entries (2 KiB) keeps the full previous `t1` row resident
// across scanlines for 32- and 64-wide N64 textures instead of thrashing on
// every 16th column.
const PREPARED_TEXEL_CACHE_ROW_BITS: usize = 2;
const PREPARED_TEXEL_CACHE_COLUMN_BITS: usize = 6;
const PREPARED_TEXEL_CACHE_LEN: usize =
    1 << (PREPARED_TEXEL_CACHE_ROW_BITS + PREPARED_TEXEL_CACHE_COLUMN_BITS);
const PREPARED_TEXEL_CACHE_ROW_MASK: u16 = (1 << PREPARED_TEXEL_CACHE_ROW_BITS) - 1;
const PREPARED_TEXEL_CACHE_COLUMN_MASK: u16 = (1 << PREPARED_TEXEL_CACHE_COLUMN_BITS) - 1;
/// Largest column/row the addressing path can produce.
const PREPARED_TEXEL_CACHE_AXIS_LIMIT: u16 = 0x7fff;

/// Packed cache identity of one addressed texel, or `None` when the texel sits
/// above the 15-bit axis limit and must bypass the cache.
#[inline(always)]
fn prepared_texel_cache_tag(addressed: AddressedTmemTexel) -> Option<u32> {
    let column = addressed.column();
    let row = addressed.row();
    if column > PREPARED_TEXEL_CACHE_AXIS_LIMIT || row > PREPARED_TEXEL_CACHE_AXIS_LIMIT {
        return None;
    }
    let parity = match addressed.first_row_parity() {
        TmemFirstRowParity::Even => 0u32,
        TmemFirstRowParity::Odd => 1u32,
    };
    let packed = u32::from(column) | (u32::from(row) << 15) | (parity << 30);
    Some(packed + 1)
}

/// Cache slot for one addressed texel: 2 row bits x 6 column bits.
#[inline(always)]
fn prepared_texel_cache_index(addressed: AddressedTmemTexel) -> usize {
    let row = usize::from(addressed.row() & PREPARED_TEXEL_CACHE_ROW_MASK);
    let column = usize::from(addressed.column() & PREPARED_TEXEL_CACHE_COLUMN_MASK);
    (row << PREPARED_TEXEL_CACHE_COLUMN_BITS) | column
}

#[derive(Clone, Copy)]
struct PreparedTexelCacheEntry {
    tag: u32,
    rgba8888: [u8; 4],
}

const EMPTY_PREPARED_TEXEL_CACHE_ENTRY: PreparedTexelCacheEntry = PreparedTexelCacheEntry {
    tag: 0,
    rgba8888: [0; 4],
};

/// One signed RDP texture coordinate with five fractional bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextureCoordinateS10_5(i16);

impl TextureCoordinateS10_5 {
    pub const fn from_raw(raw: i16) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> i16 {
        self.0
    }
}

/// One point sampler's already-quantized S/T coordinate pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PointSampleCoordinates {
    s: TextureCoordinateS10_5,
    t: TextureCoordinateS10_5,
}

impl PointSampleCoordinates {
    pub const fn new(s: TextureCoordinateS10_5, t: TextureCoordinateS10_5) -> Self {
        Self { s, t }
    }

    pub const fn s(self) -> TextureCoordinateS10_5 {
        self.s
    }

    pub const fn t(self) -> TextureCoordinateS10_5 {
        self.t
    }
}

/// Point coordinates plus the unresolved physical first-row parity input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PointSampleRequest {
    coordinates: PointSampleCoordinates,
    first_row_parity: TmemFirstRowParity,
}

/// Five-bit position of one sample inside its post-tile-shift texture cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextureCellFractions {
    s: u8,
    t: u8,
}

#[cfg(test)]
impl TextureCellFractions {
    pub const fn s_five_bit(self) -> u8 {
        self.s
    }

    pub const fn t_five_bit(self) -> u8 {
        self.t
    }
}

/// One semantic corner of the integer texture cell containing a sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextureCellCorner {
    UpperLeft,
    LowerLeft,
    UpperRight,
    LowerRight,
}

#[cfg(test)]
impl TextureCellCorner {
    const fn index(self) -> usize {
        match self {
            Self::UpperLeft => 0,
            Self::LowerLeft => 1,
            Self::UpperRight => 2,
            Self::LowerRight => 3,
        }
    }
}

impl fmt::Display for TextureCellCorner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UpperLeft => formatter.write_str("upper-left"),
            Self::LowerLeft => formatter.write_str("lower-left"),
            Self::UpperRight => formatter.write_str("upper-right"),
            Self::LowerRight => formatter.write_str("lower-right"),
        }
    }
}

/// Four independently addressed corners around one point coordinate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressedTextureCell {
    fractions: TextureCellFractions,
    corners: [AddressedTmemTexel; 4],
}

#[cfg(test)]
impl AddressedTextureCell {
    pub const fn fractions(self) -> TextureCellFractions {
        self.fractions
    }

    pub const fn corner(self, corner: TextureCellCorner) -> AddressedTmemTexel {
        self.corners[corner.index()]
    }

    pub const fn corners(self) -> [AddressedTmemTexel; 4] {
        self.corners
    }
}

/// Four decoded corners bound to their committed physical-TMEM snapshot.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommittedTextureCell {
    addressed: AddressedTextureCell,
    texels: [DecodedPhysicalTexel; 4],
}

#[cfg(test)]
impl CommittedTextureCell {
    pub const fn addressed(self) -> AddressedTextureCell {
        self.addressed
    }

    pub const fn corner(self, corner: TextureCellCorner) -> DecodedPhysicalTexel {
        self.texels[corner.index()]
    }

    pub const fn texels(self) -> [DecodedPhysicalTexel; 4] {
        self.texels
    }
}

impl PointSampleRequest {
    pub const fn new(
        coordinates: PointSampleCoordinates,
        first_row_parity: TmemFirstRowParity,
    ) -> Self {
        Self {
            coordinates,
            first_row_parity,
        }
    }

    pub const fn coordinates(self) -> PointSampleCoordinates {
        self.coordinates
    }

    pub const fn first_row_parity(self) -> TmemFirstRowParity {
        self.first_row_parity
    }
}

/// Why a committed point sample could not be produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PointSampleError {
    #[error("{0}")]
    Read(#[from] PhysicalTexelReadError),
}

/// Why a committed four-corner texture-cell gather could not complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TextureCellSampleError {
    #[error("{corner} texture-cell read failed: {source}")]
    Read {
        corner: TextureCellCorner,
        #[source]
        source: PhysicalTexelReadError,
    },
}

/// Why the filter selected by OtherMode could not produce one texture sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TextureSampleError {
    #[error("{0}")]
    Point(#[from] PointSampleError),
    #[error("{0}")]
    Cell(#[from] TextureCellSampleError),
    #[error("reserved RDP texture-filter encoding reached the production sampler")]
    ReservedFilter,
}

/// Resolves one point-sampled S10.5 coordinate pair to integer tile indices.
///
/// This does not infer first-row parity, select a texture filter, convert a
/// floating-point or perspective coordinate, or read TMEM.
///
/// Kept bit-identical as the differential oracle the `#[cfg(test)]` sampler
/// tests compare `PreparedTextureSampler` against. The production sampler now
/// addresses through precomputed [`PreparedAxisAddress`], so nothing in the
/// lib build calls this; the tests do.
#[inline]
#[allow(
    dead_code,
    reason = "reference addressing path retained as the test oracle; the \
              production sampler addresses via PreparedAxisAddress"
)]
pub fn address_point_texel(
    tile: TileDescriptor,
    size: TileSize,
    request: PointSampleRequest,
) -> AddressedTmemTexel {
    let coordinates = request.coordinates();
    let s = address_axis(
        TextureAxis::S,
        coordinates.s(),
        tile.shift_s(),
        size.low_s(),
        size.high_s(),
        tile.s_mode(),
        tile.mask_s(),
    );
    let t = address_axis(
        TextureAxis::T,
        coordinates.t(),
        tile.shift_t(),
        size.low_t(),
        size.high_t(),
        tile.t_mode(),
        tile.mask_t(),
    );
    AddressedTmemTexel::new(s.taps[0], t.taps[0], request.first_row_parity())
}

/// Addresses all four corners of the integer cell containing one S10.5 point.
///
/// This exposes the exact post-shift, post-origin five-bit fractions but does
/// not select a texture filter or decide which corners a filter consumes.
///
/// Kept bit-identical as the differential oracle the `#[cfg(test)]` sampler
/// tests compare `PreparedTextureSampler` against; the production sampler
/// addresses through precomputed [`PreparedAxisAddress`], so only the tests
/// call this in a lib build.
#[inline]
#[allow(
    dead_code,
    reason = "reference addressing path retained as the test oracle; the \
              production sampler addresses via PreparedAxisAddress"
)]
pub fn address_texture_cell(
    tile: TileDescriptor,
    size: TileSize,
    request: PointSampleRequest,
) -> AddressedTextureCell {
    let coordinates = request.coordinates();
    let s = address_axis(
        TextureAxis::S,
        coordinates.s(),
        tile.shift_s(),
        size.low_s(),
        size.high_s(),
        tile.s_mode(),
        tile.mask_s(),
    );
    let t = address_axis(
        TextureAxis::T,
        coordinates.t(),
        tile.shift_t(),
        size.low_t(),
        size.high_t(),
        tile.t_mode(),
        tile.mask_t(),
    );
    let [s0, s1] = s.taps;
    let [t0, t1] = t.taps;
    let parity = request.first_row_parity();
    AddressedTextureCell {
        fractions: TextureCellFractions {
            s: s.fraction,
            t: t.fraction,
        },
        corners: [
            AddressedTmemTexel::new(s0, t0, parity),
            AddressedTmemTexel::new(s0, t1, parity),
            AddressedTmemTexel::new(s1, t0, parity),
            AddressedTmemTexel::new(s1, t1, parity),
        ],
    }
}

/// Point-samples one texel from an immutable committed physical-TMEM state.
///
/// Addressing is completed before [`read_committed_texel`] observes physical
/// state. The returned color retains that reader's exact state/generation
/// snapshot identity.
#[cfg(test)]
pub fn sample_committed_point(
    state: &PhysicalTmemState,
    tile: TileDescriptor,
    size: TileSize,
    request: PointSampleRequest,
    lut_mode: TextureLutMode,
) -> Result<DecodedPhysicalTexel, PointSampleError> {
    sample_point(state, tile, size, request, lut_mode)
}

/// Point-samples one texel from any physical-TMEM image -- durable state or
/// a sealed-but-unpublished [`super::PendingTmemTransaction`] post-image
/// (via [`super::PendingTmemTransaction::pending_image`]).
///
/// [`sample_committed_point`] above is this function at
/// `S = PhysicalTmemState`; there is one addressing path and one reader,
/// not two. The returned texel's `snapshot()` distinguishes which image was
/// observed -- `TmemSnapshotIdentity::Committed` for durable state,
/// `Proposed` for a post-image -- so a caller requiring durability rejects
/// the proposal case by name instead of being handed a fabricated durable
/// receipt.
#[cfg(test)]
pub fn sample_point<S: TmemByteSource + ?Sized>(
    state: &S,
    tile: TileDescriptor,
    size: TileSize,
    request: PointSampleRequest,
    lut_mode: TextureLutMode,
) -> Result<DecodedPhysicalTexel, PointSampleError> {
    let addressed = address_point_texel(tile, size, request);
    read_texel(state, tile, addressed, lut_mode).map_err(Into::into)
}

/// Samples one texel through the RDP filter selected by OtherMode.
///
/// Point mode performs one physical read. Bilinear mode uses the RDP's
/// three-nearest triangular interpolation, and Average uses all four cell
/// corners. The same typed address/read path serves durable and pending TMEM
/// images, so filter selection cannot change snapshot authority.
#[cfg(test)]
pub fn sample_texture<S: TmemByteSource + ?Sized>(
    state: &S,
    tile: TileDescriptor,
    size: TileSize,
    request: PointSampleRequest,
    lut_mode: TextureLutMode,
    filter: TextureFilter,
) -> Result<[u8; 4], TextureSampleError> {
    match filter {
        TextureFilter::Point => sample_point(state, tile, size, request, lut_mode)
            .map(|sample| sample.texel().rgba8888())
            .map_err(Into::into),
        TextureFilter::Reserved => Err(TextureSampleError::ReservedFilter),
        TextureFilter::Average | TextureFilter::Bilinear => {
            let addressed = address_texture_cell(tile, size, request);
            let fractions = addressed.fractions();
            let sf = i64::from(fractions.s_five_bit());
            let tf = i64::from(fractions.t_five_bit());
            // Hardware `G_TF_AVERAGE` (`MID_TEXEL`, paraLLEl-RDP `shaders/texture.h`):
            // 4-corner box average applies ONLY at exact texel center `(0.5, 0.5)`;
            // every other fractional coordinate uses standard 3-point bilinear.
            if filter == TextureFilter::Average
                && sf == TEXEL_FRACTION_HALF_SCALE
                && tf == TEXEL_FRACTION_HALF_SCALE
            {
                return gather_texture_cell(state, tile, size, request, lut_mode)
                    .map(average_texture_cell)
                    .map_err(Into::into);
            }
            let read = |corner, weight| {
                weighted_corner(
                    || {
                        read_texel(state, tile, addressed.corner(corner), lut_mode)
                            .map(|sample| sample.texel().rgba8888())
                    },
                    corner,
                    weight,
                )
            };
            if sf + tf <= TEXEL_FRACTION_SCALE {
                Ok(filter_three_nearest_lower(
                    read(TextureCellCorner::UpperLeft, TEXEL_FRACTION_SCALE - sf - tf)?,
                    read(TextureCellCorner::UpperRight, sf)?,
                    read(TextureCellCorner::LowerLeft, tf)?,
                    sf as i32,
                    tf as i32,
                ))
            } else {
                Ok(filter_three_nearest_upper(
                    read(
                        TextureCellCorner::LowerRight,
                        sf + tf - TEXEL_FRACTION_SCALE,
                    )?,
                    read(TextureCellCorner::LowerLeft, TEXEL_FRACTION_SCALE - sf)?,
                    read(TextureCellCorner::UpperRight, TEXEL_FRACTION_SCALE - tf)?,
                    sf as i32,
                    tf as i32,
                ))
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum TextureAxis {
    S,
    T,
}

struct AxisSample {
    taps: [u16; 2],
    fraction: u8,
}

/// paraLLEl-RDP 1cecd042, texture.h clamp_and_shift_coord and sample_texture.
/// A reversed clamped interval selects either zero or the ten-bit difference.
/// Both have zero fraction. Resolve the two high taps once per prepared axis.
#[derive(Clone, Copy)]
pub(super) struct ReversedClamp {
    high: i16,
    high_taps: [u16; 2],
}

impl ReversedClamp {
    pub(super) fn new(
        axis: TextureAxis,
        low: u32,
        high: u32,
        mask: u32,
        clamp: bool,
        mirror: bool,
    ) -> Option<Self> {
        if (mask != 0 && !clamp) || (high >> 2) >= (low >> 2) {
            return None;
        }
        let endpoint = (high >> 2).wrapping_sub(low >> 2) & 0x3ff;
        let mask = mask.min(10);
        let mut taps = [endpoint, endpoint + 1].map(|coord| {
            if mask == 0 {
                return coord as u16;
            }
            let bit = 1 << mask;
            let coord = if mirror && coord & bit != 0 {
                !coord
            } else {
                coord
            };
            (coord & (bit - 1)) as u16
        });
        if matches!(axis, TextureAxis::T) {
            // Reduce only the base. The neighbor can carry to row 256,
            // or wrap back by at most 255 rows after masking.
            let delta = (i32::from(taps[1]) - i32::from(taps[0])).max(-255);
            taps[0] &= 0xff;
            taps[1] = (i32::from(taps[0]) + delta) as u16;
        }
        Some(Self {
            high: (high * TILE_TO_TEXEL_FRACTION_SCALE as u32) as i16,
            high_taps: taps,
        })
    }

    fn from_tile(
        axis: TextureAxis,
        low: TileCoordinate,
        high: TileCoordinate,
        mode: TileAddressMode,
        mask: u8,
    ) -> Option<Self> {
        Self::new(
            axis,
            low.raw().into(),
            high.raw().into(),
            mask.into(),
            mode.clamp(),
            mode.mirror(),
        )
    }

    pub(super) fn footprint(self) -> [u32; 4] {
        [0, 1, self.high_taps[0].into(), self.high_taps[1].into()]
    }

    #[inline(always)]
    fn sample(self, shifted: i64) -> AxisSample {
        // Left shifts re-enter the signed 16-bit coordinate domain.
        let taps = if shifted as i16 >= self.high {
            self.high_taps
        } else {
            [0, 1]
        };
        AxisSample { taps, fraction: 0 }
    }
}

#[derive(Clone, Copy)]
struct PreparedAxisAddress {
    shift: u8,
    origin: i32,
    clamps: bool,
    clamp_max: i32,
    reversed: Option<ReversedClamp>,
    mask: u8,
    low_mask: i32,
    mirror_bit: i32,
    mirror: bool,
}

impl PreparedAxisAddress {
    fn new(
        axis: TextureAxis,
        shift: u8,
        low: TileCoordinate,
        high: TileCoordinate,
        mode: TileAddressMode,
        mask: u8,
    ) -> Self {
        debug_assert!(shift <= 15);
        debug_assert!(mask <= 15);
        let clamps = mask == 0 || mode.clamp();
        let reversed = ReversedClamp::from_tile(axis, low, high, mode, mask);
        let clamp_max = i32::from(high.integer()) - i32::from(low.integer());
        Self {
            shift,
            origin: i32::from(low.raw()) * (TILE_TO_TEXEL_FRACTION_SCALE as i32),
            clamps: clamps && reversed.is_none(),
            clamp_max,
            reversed,
            mask,
            low_mask: (1_i32 << mask) - 1,
            mirror_bit: 1_i32 << mask,
            mirror: mode.mirror(),
        }
    }

    /// Post-shift, post-origin coordinate split into base texel and five-bit
    /// fraction. `>> 5` is floor division and `& 31` the nonnegative remainder
    /// for the positive divisor 32, matching `div_euclid`/`rem_euclid` over
    /// every reachable coordinate (i16 shifted by at most 5 fits in i32).
    #[inline(always)]
    fn resolve(&self, coordinate: TextureCoordinateS10_5) -> AxisSample {
        let raw = i32::from(coordinate.raw());
        let shifted = match self.shift {
            0 => raw,
            1..=10 => raw >> self.shift,
            11..=15 => raw << (16 - self.shift),
            _ => unreachable!("G_SETTILE shift is a four-bit field"),
        };
        if let Some(clamp) = self.reversed {
            return clamp.sample(i64::from(shifted));
        }
        let relative = shifted - self.origin;
        let base = relative >> TEXEL_FRACTION_BITS;
        AxisSample {
            taps: [self.address(base), self.address(base + 1)],
            fraction: (relative & ((TEXEL_FRACTION_SCALE - 1) as i32)) as u8,
        }
    }

    #[inline(always)]
    fn resolve_point(&self, coordinate: TextureCoordinateS10_5) -> u16 {
        let raw = i32::from(coordinate.raw());
        let shifted = match self.shift {
            0 => raw,
            1..=10 => raw >> self.shift,
            11..=15 => raw << (16 - self.shift),
            _ => unreachable!("G_SETTILE shift is a four-bit field"),
        };
        if let Some(clamp) = self.reversed {
            return clamp.sample(i64::from(shifted)).taps[0];
        }
        let relative = shifted - self.origin;
        self.address(relative >> TEXEL_FRACTION_BITS)
    }

    /// Clamp, then mirror/mask, one base texel; mirrors `address_axis_texel`
    /// with the per-axis parameters precomputed.
    #[inline(always)]
    fn address(&self, coordinate: i32) -> u16 {
        let coordinate = if self.clamps {
            coordinate.clamp(0, self.clamp_max)
        } else {
            coordinate
        };
        if self.mask == 0 {
            return coordinate as u16;
        }
        let addressed = if self.mirror && coordinate & self.mirror_bit != 0 {
            (!coordinate) & self.low_mask
        } else {
            coordinate & self.low_mask
        };
        addressed as u16
    }
}

#[derive(Clone, Copy)]
pub struct PreparedTextureSampler {
    s_axis: PreparedAxisAddress,
    t_axis: PreparedAxisAddress,
    filter: TextureFilter,
    reader: PreparedTexelReader,
}

impl PreparedTextureSampler {
    pub fn try_new(
        tile: TileDescriptor,
        size: TileSize,
        lut_mode: TextureLutMode,
        filter: TextureFilter,
    ) -> Result<Self, TextureSampleError> {
        if filter == TextureFilter::Reserved {
            return Err(TextureSampleError::ReservedFilter);
        }
        Ok(Self {
            s_axis: PreparedAxisAddress::new(
                TextureAxis::S,
                tile.shift_s(),
                size.low_s(),
                size.high_s(),
                tile.s_mode(),
                tile.mask_s(),
            ),
            t_axis: PreparedAxisAddress::new(
                TextureAxis::T,
                tile.shift_t(),
                size.low_t(),
                size.high_t(),
                tile.t_mode(),
                tile.mask_t(),
            ),
            filter,
            reader: PreparedTexelReader::try_new(tile, lut_mode).map_err(PointSampleError::from)?,
        })
    }

    pub(crate) fn bind<S: TmemByteSource + ?Sized>(
        self,
        state: &S,
    ) -> BoundPreparedTextureSampler<'_, S> {
        BoundPreparedTextureSampler {
            s_axis: self.s_axis,
            t_axis: self.t_axis,
            filter: self.filter,
            reader: self.reader.bind(state),
            texel_cache: [EMPTY_PREPARED_TEXEL_CACHE_ENTRY; PREPARED_TEXEL_CACHE_LEN],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ResolvedRowT {
    Point(u16),
    Filtered { t0: u16, t1: u16, tf: i32 },
}

pub(crate) struct BoundPreparedTextureSampler<'a, S: TmemByteSource + ?Sized> {
    s_axis: PreparedAxisAddress,
    t_axis: PreparedAxisAddress,
    filter: TextureFilter,
    reader: super::BoundPreparedTexelReader<'a, S>,
    texel_cache: [PreparedTexelCacheEntry; PREPARED_TEXEL_CACHE_LEN],
}

impl<S: TmemByteSource + ?Sized> BoundPreparedTextureSampler<'_, S> {
    #[inline(always)]
    fn read(&mut self, addressed: AddressedTmemTexel) -> Result<[u8; 4], PhysicalTexelReadError> {
        let Some(tag) = prepared_texel_cache_tag(addressed) else {
            return self.read_miss(addressed, None);
        };
        let index = prepared_texel_cache_index(addressed);
        let cached = self.texel_cache[index];
        if cached.tag == tag {
            return Ok(cached.rgba8888);
        }
        self.read_miss(addressed, Some((tag, index)))
    }

    #[cold]
    #[inline(never)]
    fn read_miss(
        &mut self,
        addressed: AddressedTmemTexel,
        slot: Option<(u32, usize)>,
    ) -> Result<[u8; 4], PhysicalTexelReadError> {
        let rgba8888 = self.reader.read_rgba8888(addressed)?;
        if let Some((tag, index)) = slot {
            self.texel_cache[index] = PreparedTexelCacheEntry { tag, rgba8888 };
        }
        Ok(rgba8888)
    }

    #[inline(always)]
    fn read_coord(
        &mut self,
        column: u16,
        row: u16,
        parity: TmemFirstRowParity,
        parity_bit: u32,
    ) -> Result<[u8; 4], PhysicalTexelReadError> {
        if column <= PREPARED_TEXEL_CACHE_AXIS_LIMIT && row <= PREPARED_TEXEL_CACHE_AXIS_LIMIT {
            let tag = (u32::from(column) | (u32::from(row) << 15) | parity_bit) + 1;
            let index = (usize::from(row & PREPARED_TEXEL_CACHE_ROW_MASK)
                << PREPARED_TEXEL_CACHE_COLUMN_BITS)
                | usize::from(column & PREPARED_TEXEL_CACHE_COLUMN_MASK);
            let cached = self.texel_cache[index];
            if cached.tag == tag {
                return Ok(cached.rgba8888);
            }
            return self.read_miss(AddressedTmemTexel::new(column, row, parity), Some((tag, index)));
        }
        self.read_miss(AddressedTmemTexel::new(column, row, parity), None)
    }

    #[inline]
    fn address_point(&self, request: PointSampleRequest) -> AddressedTmemTexel {
        let coordinates = request.coordinates();
        let s0 = self.s_axis.resolve_point(coordinates.s());
        let t0 = self.t_axis.resolve_point(coordinates.t());
        AddressedTmemTexel::new(s0, t0, request.first_row_parity())
    }

    #[cfg(test)]
    #[inline]
    fn address_cell(&self, request: PointSampleRequest) -> AddressedTextureCell {
        let coordinates = request.coordinates();
        let s = self.s_axis.resolve(coordinates.s());
        let t = self.t_axis.resolve(coordinates.t());
        let [s0, s1] = s.taps;
        let [t0, t1] = t.taps;
        let parity = request.first_row_parity();
        AddressedTextureCell {
            fractions: TextureCellFractions {
                s: s.fraction,
                t: t.fraction,
            },
            corners: [
                AddressedTmemTexel::new(s0, t0, parity),
                AddressedTmemTexel::new(s0, t1, parity),
                AddressedTmemTexel::new(s1, t0, parity),
                AddressedTmemTexel::new(s1, t1, parity),
            ],
        }
    }

    #[inline]
    pub(crate) fn resolve_row_t(&self, t: TextureCoordinateS10_5) -> ResolvedRowT {
        if self.filter == TextureFilter::Point {
            ResolvedRowT::Point(self.t_axis.resolve_point(t))
        } else {
            let resolved = self.t_axis.resolve(t);
            ResolvedRowT::Filtered {
                t0: resolved.taps[0],
                t1: resolved.taps[1],
                tf: i32::from(resolved.fraction),
            }
        }
    }

    /// Samples one texel along a constant-`T` scanline whose `T` axis was
    /// already resolved once for the row via [`Self::resolve_row_t`].
    /// Bit-identical to [`Self::sample`].
    #[inline]
    pub(crate) fn sample_with_resolved_t(
        &mut self,
        s_coord: TextureCoordinateS10_5,
        row_t: ResolvedRowT,
        parity: TmemFirstRowParity,
    ) -> Result<[u8; 4], TextureSampleError> {
        let parity_bit = match parity {
            TmemFirstRowParity::Even => 0u32,
            TmemFirstRowParity::Odd => 1u32 << 30,
        };
        match row_t {
            ResolvedRowT::Point(t0) => {
                let s0 = self.s_axis.resolve_point(s_coord);
                self.read_coord(s0, t0, parity, parity_bit)
                    .map_err(PointSampleError::from)
                    .map_err(Into::into)
            }
            ResolvedRowT::Filtered { t0, t1, tf } => {
                let s = self.s_axis.resolve(s_coord);
                let [s0, s1] = s.taps;
                let sf = i32::from(s.fraction);
                if sf == 0 && tf == 0 {
                    return self
                        .read_coord(s0, t0, parity, parity_bit)
                        .map_err(|source| TextureCellSampleError::Read {
                            corner: TextureCellCorner::UpperLeft,
                            source,
                        })
                        .map_err(Into::into);
                }
                if tf == 0 {
                    const SCALE: i32 = TEXEL_FRACTION_SCALE as i32;
                    let c00 = if SCALE - sf == 0 {
                        [0; 4]
                    } else {
                        self.read_coord(s0, t0, parity, parity_bit)
                            .map_err(|source| TextureCellSampleError::Read {
                                corner: TextureCellCorner::UpperLeft,
                                source,
                            })?
                    };
                    let c10 = self
                        .read_coord(s1, t0, parity, parity_bit)
                        .map_err(|source| TextureCellSampleError::Read {
                            corner: TextureCellCorner::UpperRight,
                            source,
                        })?;
                    return Ok(filter_three_nearest_lower(c00, c10, [0; 4], sf, 0));
                }
                if self.filter == TextureFilter::Average
                    && sf == TEXEL_FRACTION_HALF_SCALE as i32
                    && tf == TEXEL_FRACTION_HALF_SCALE as i32
                {
                    let c00 = self
                        .read_coord(s0, t0, parity, parity_bit)
                        .map_err(|source| TextureCellSampleError::Read {
                            corner: TextureCellCorner::UpperLeft,
                            source,
                        })?;
                    let c01 = self
                        .read_coord(s0, t1, parity, parity_bit)
                        .map_err(|source| TextureCellSampleError::Read {
                            corner: TextureCellCorner::LowerLeft,
                            source,
                        })?;
                    let c10 = self
                        .read_coord(s1, t0, parity, parity_bit)
                        .map_err(|source| TextureCellSampleError::Read {
                            corner: TextureCellCorner::UpperRight,
                            source,
                        })?;
                    let c11 = self
                        .read_coord(s1, t1, parity, parity_bit)
                        .map_err(|source| TextureCellSampleError::Read {
                            corner: TextureCellCorner::LowerRight,
                            source,
                        })?;
                    return Ok(average_rgba_texture_cell([c00, c01, c10, c11]));
                }
                const SCALE: i32 = TEXEL_FRACTION_SCALE as i32;
                if sf + tf <= SCALE {
                    let c00 = if SCALE - sf - tf == 0 {
                        [0; 4]
                    } else {
                        self.read_coord(s0, t0, parity, parity_bit)
                            .map_err(|source| TextureCellSampleError::Read {
                                corner: TextureCellCorner::UpperLeft,
                                source,
                            })?
                    };
                    let c10 = if sf == 0 {
                        [0; 4]
                    } else {
                        self.read_coord(s1, t0, parity, parity_bit)
                            .map_err(|source| TextureCellSampleError::Read {
                                corner: TextureCellCorner::UpperRight,
                                source,
                            })?
                    };
                    let c01 = self
                        .read_coord(s0, t1, parity, parity_bit)
                        .map_err(|source| TextureCellSampleError::Read {
                            corner: TextureCellCorner::LowerLeft,
                            source,
                        })?;
                    Ok(filter_three_nearest_lower(c00, c10, c01, sf, tf))
                } else {
                    let c11 = if sf + tf - SCALE == 0 {
                        [0; 4]
                    } else {
                        self.read_coord(s1, t1, parity, parity_bit)
                            .map_err(|source| TextureCellSampleError::Read {
                                corner: TextureCellCorner::LowerRight,
                                source,
                            })?
                    };
                    let c01 = if SCALE - sf == 0 {
                        [0; 4]
                    } else {
                        self.read_coord(s0, t1, parity, parity_bit)
                            .map_err(|source| TextureCellSampleError::Read {
                                corner: TextureCellCorner::LowerLeft,
                                source,
                            })?
                    };
                    let c10 = if SCALE - tf == 0 {
                        [0; 4]
                    } else {
                        self.read_coord(s1, t0, parity, parity_bit)
                            .map_err(|source| TextureCellSampleError::Read {
                                corner: TextureCellCorner::UpperRight,
                                source,
                            })?
                    };
                    Ok(filter_three_nearest_upper(c11, c01, c10, sf, tf))
                }
            }
        }
    }

    #[inline]
    pub fn sample_copy_index8(
        &mut self,
        request: PointSampleRequest,
    ) -> Result<[u8; 4], TextureSampleError> {
        let addressed = self.address_point(request);
        self.reader
            .read_copy_index8(addressed)
            .map_err(PointSampleError::from)
            .map_err(Into::into)
    }

    #[inline]
    pub fn sample(&mut self, request: PointSampleRequest) -> Result<[u8; 4], TextureSampleError> {
        if self.filter == TextureFilter::Point {
            let addressed = self.address_point(request);
            return self
                .read(addressed)
                .map_err(PointSampleError::from)
                .map_err(Into::into);
        }

        let coordinates = request.coordinates();
        let s = self.s_axis.resolve(coordinates.s());
        let t = self.t_axis.resolve(coordinates.t());
        let [s0, s1] = s.taps;
        let [t0, t1] = t.taps;
        let parity = request.first_row_parity();
        let parity_bit = match parity {
            TmemFirstRowParity::Even => 0u32,
            TmemFirstRowParity::Odd => 1u32 << 30,
        };
        let sf = i32::from(s.fraction);
        let tf = i32::from(t.fraction);
        if sf == 0 && tf == 0 {
            return self
                .read_coord(s0, t0, parity, parity_bit)
                .map_err(|source| TextureCellSampleError::Read {
                    corner: TextureCellCorner::UpperLeft,
                    source,
                })
                .map_err(Into::into);
        }
        if self.filter == TextureFilter::Average
            && sf == TEXEL_FRACTION_HALF_SCALE as i32
            && tf == TEXEL_FRACTION_HALF_SCALE as i32
        {
            let c00 = self
                .read_coord(s0, t0, parity, parity_bit)
                .map_err(|source| TextureCellSampleError::Read {
                    corner: TextureCellCorner::UpperLeft,
                    source,
                })?;
            let c01 = self
                .read_coord(s0, t1, parity, parity_bit)
                .map_err(|source| TextureCellSampleError::Read {
                    corner: TextureCellCorner::LowerLeft,
                    source,
                })?;
            let c10 = self
                .read_coord(s1, t0, parity, parity_bit)
                .map_err(|source| TextureCellSampleError::Read {
                    corner: TextureCellCorner::UpperRight,
                    source,
                })?;
            let c11 = self
                .read_coord(s1, t1, parity, parity_bit)
                .map_err(|source| TextureCellSampleError::Read {
                    corner: TextureCellCorner::LowerRight,
                    source,
                })?;
            return Ok(average_rgba_texture_cell([c00, c01, c10, c11]));
        }
        const SCALE: i32 = TEXEL_FRACTION_SCALE as i32;
        if sf + tf <= SCALE {
            let c00 = if SCALE - sf - tf == 0 {
                [0; 4]
            } else {
                self.read_coord(s0, t0, parity, parity_bit)
                    .map_err(|source| TextureCellSampleError::Read {
                        corner: TextureCellCorner::UpperLeft,
                        source,
                    })?
            };
            let c10 = if sf == 0 {
                [0; 4]
            } else {
                self.read_coord(s1, t0, parity, parity_bit)
                    .map_err(|source| TextureCellSampleError::Read {
                        corner: TextureCellCorner::UpperRight,
                        source,
                    })?
            };
            let c01 = if tf == 0 {
                [0; 4]
            } else {
                self.read_coord(s0, t1, parity, parity_bit)
                    .map_err(|source| TextureCellSampleError::Read {
                        corner: TextureCellCorner::LowerLeft,
                        source,
                    })?
            };
            Ok(filter_three_nearest_lower(c00, c10, c01, sf, tf))
        } else {
            let c11 = if sf + tf - SCALE == 0 {
                [0; 4]
            } else {
                self.read_coord(s1, t1, parity, parity_bit)
                    .map_err(|source| TextureCellSampleError::Read {
                        corner: TextureCellCorner::LowerRight,
                        source,
                    })?
            };
            let c01 = if SCALE - sf == 0 {
                [0; 4]
            } else {
                self.read_coord(s0, t1, parity, parity_bit)
                    .map_err(|source| TextureCellSampleError::Read {
                        corner: TextureCellCorner::LowerLeft,
                        source,
                    })?
            };
            let c10 = if SCALE - tf == 0 {
                [0; 4]
            } else {
                self.read_coord(s1, t0, parity, parity_bit)
                    .map_err(|source| TextureCellSampleError::Read {
                        corner: TextureCellCorner::UpperRight,
                        source,
                    })?
            };
            Ok(filter_three_nearest_upper(c11, c01, c10, sf, tf))
        }
    }
}

/// Reads all four semantic corners around one point from committed TMEM.
///
/// All addressing completes before the first physical read. Production
/// three-nearest sampling uses [`PreparedTextureSampler`] instead so the
/// unused fourth corner cannot create a false validity failure.
#[cfg(test)]
pub fn gather_committed_texture_cell(
    state: &PhysicalTmemState,
    tile: TileDescriptor,
    size: TileSize,
    request: PointSampleRequest,
    lut_mode: TextureLutMode,
) -> Result<CommittedTextureCell, TextureCellSampleError> {
    gather_texture_cell(state, tile, size, request, lut_mode)
}

/// Reads all four semantic corners from any physical-TMEM image.
#[cfg(test)]
pub fn gather_texture_cell<S: TmemByteSource + ?Sized>(
    state: &S,
    tile: TileDescriptor,
    size: TileSize,
    request: PointSampleRequest,
    lut_mode: TextureLutMode,
) -> Result<CommittedTextureCell, TextureCellSampleError> {
    let addressed = address_texture_cell(tile, size, request);
    let read = |corner| {
        read_texel(state, tile, addressed.corner(corner), lut_mode)
            .map_err(|source| TextureCellSampleError::Read { corner, source })
    };
    let texels = [
        read(TextureCellCorner::UpperLeft)?,
        read(TextureCellCorner::LowerLeft)?,
        read(TextureCellCorner::UpperRight)?,
        read(TextureCellCorner::LowerRight)?,
    ];
    debug_assert!(texels
        .iter()
        .all(|texel| texel.snapshot() == texels[0].snapshot()));
    Ok(CommittedTextureCell { addressed, texels })
}

/// Four-corner box average selected by `TextureFilter::Average`.
#[cfg(test)]
pub fn average_texture_cell(cell: CommittedTextureCell) -> [u8; 4] {
    let texels = cell.texels().map(|sample| sample.texel().rgba8888());
    average_rgba_texture_cell(texels)
}

#[inline]
fn average_rgba_texture_cell(texels: [[u8; 4]; 4]) -> [u8; 4] {
    #[inline]
    fn avg(texels: [[u8; 4]; 4], ch: usize) -> u8 {
        let sum = u16::from(texels[0][ch])
            + u16::from(texels[1][ch])
            + u16::from(texels[2][ch])
            + u16::from(texels[3][ch]);
        ((sum + 2) / 4) as u8
    }
    [
        avg(texels, 0),
        avg(texels, 1),
        avg(texels, 2),
        avg(texels, 3),
    ]
}

const TEXEL_FRACTION_HALF_SCALE: i64 = TEXEL_FRACTION_SCALE / 2;

/// The RDP's "three nearest" triangular interpolation of a committed 2x2
/// texture cell, selected by which half of the cell's diagonal the sample
/// falls in. Not a 4-tap/box average — [`average_texture_cell`] implements
/// that separately selected mode.
///
/// Nintendo's Programming Manual, "TF: Texture Filter" and "Sampling
/// Overview," define this triangular selection; the fixed-point formula
/// below ports `fn64-render-reference`'s already-tested
/// `filter_three_nearest_s10_5`
/// (`crates/fn64-render-reference/src/gbi/types.rs:954-972`). That
/// function's corner order is `[c00, c10, c01, c11]` = `[UpperLeft,
/// UpperRight, LowerLeft, LowerRight]`; `CommittedTextureCell`'s stored order
/// is `[UpperLeft, LowerLeft, UpperRight, LowerRight]`, so this remaps by
/// named corner rather than reusing the reference array literally.
///
/// The round-to-nearest, clamp-to-`u8` output policy matches the reference
/// lane exactly. Public documentation does not establish the silicon filter
/// accumulator width or its tie-break rule; this is a preserved convention,
/// not a verified hardware fact.
#[cfg(test)]
pub fn filter_three_nearest_committed_cell(cell: CommittedTextureCell) -> [u8; 4] {
    let fractions = cell.addressed().fractions();
    let c00 = cell.corner(TextureCellCorner::UpperLeft).texel().rgba8888();
    let c10 = cell
        .corner(TextureCellCorner::UpperRight)
        .texel()
        .rgba8888();
    let c01 = cell.corner(TextureCellCorner::LowerLeft).texel().rgba8888();
    let c11 = cell
        .corner(TextureCellCorner::LowerRight)
        .texel()
        .rgba8888();
    filter_three_nearest(
        [c00, c10, c01, c11],
        i64::from(fractions.s_five_bit()),
        i64::from(fractions.t_five_bit()),
    )
}

/// Pure fixed-point arithmetic behind [`filter_three_nearest_committed_cell`],
/// taking the four corners pre-remapped to `[c00, c10, c01, c11]` = `[UpperLeft,
/// UpperRight, LowerLeft, LowerRight]` (`fn64-render-reference`'s
/// `filter_three_nearest_s10_5` order) and 5-bit `sf`/`tf` fractions in
/// `0..32`. Split out so the exhaustive differential below can drive it
/// directly against synthetic corner values, without a physical TMEM commit
/// per case.
#[cfg(test)]
fn filter_three_nearest(corners: [[u8; 4]; 4], sf: i64, tf: i64) -> [u8; 4] {
    debug_assert!((0..TEXEL_FRACTION_SCALE).contains(&sf));
    debug_assert!((0..TEXEL_FRACTION_SCALE).contains(&tf));
    let [c00, c10, c01, c11] = corners;
    if sf + tf <= TEXEL_FRACTION_SCALE {
        filter_three_nearest_lower(c00, c10, c01, sf as i32, tf as i32)
    } else {
        filter_three_nearest_upper(c11, c01, c10, sf as i32, tf as i32)
    }
}

/// The three-nearest filter multiplies each corner by `weight`, so a corner
/// with zero weight cannot change the sample and is not read: its texels
/// never reach the power-on-zero census as a dependence on undefined TMEM.
#[cfg(test)]
#[inline(always)]
fn weighted_corner(
    read: impl FnOnce() -> Result<[u8; 4], PhysicalTexelReadError>,
    corner: TextureCellCorner,
    weight: i64,
) -> Result<[u8; 4], TextureCellSampleError> {
    if weight == 0 {
        return Ok([0; 4]);
    }
    read().map_err(|source| TextureCellSampleError::Read { corner, source })
}

#[inline(always)]
fn filter_three_nearest_lower(
    c00: [u8; 4],
    c10: [u8; 4],
    c01: [u8; 4],
    sf: i32,
    tf: i32,
) -> [u8; 4] {
    const SCALE: i32 = TEXEL_FRACTION_SCALE as i32;
    const HALF: i32 = TEXEL_FRACTION_HALF_SCALE as i32;
    let eval = |channel: usize| -> u8 {
        let c00 = i32::from(c00[channel]);
        let value = c00 * SCALE
            + sf * (i32::from(c10[channel]) - c00)
            + tf * (i32::from(c01[channel]) - c00);
        let out = (value + HALF) >> TEXEL_FRACTION_BITS;
        debug_assert!((0..=255).contains(&out));
        out as u8
    };
    [eval(0), eval(1), eval(2), eval(3)]
}

#[inline(always)]
fn filter_three_nearest_upper(
    c11: [u8; 4],
    c01: [u8; 4],
    c10: [u8; 4],
    sf: i32,
    tf: i32,
) -> [u8; 4] {
    const SCALE: i32 = TEXEL_FRACTION_SCALE as i32;
    const HALF: i32 = TEXEL_FRACTION_HALF_SCALE as i32;
    let inv_sf = SCALE - sf;
    let inv_tf = SCALE - tf;
    let eval = |channel: usize| -> u8 {
        let c11 = i32::from(c11[channel]);
        let value = c11 * SCALE
            + inv_sf * (i32::from(c01[channel]) - c11)
            + inv_tf * (i32::from(c10[channel]) - c11);
        let out = (value + HALF) >> TEXEL_FRACTION_BITS;
        debug_assert!((0..=255).contains(&out));
        out as u8
    };
    [eval(0), eval(1), eval(2), eval(3)]
}

#[inline]
fn address_axis(
    axis: TextureAxis,
    coordinate: TextureCoordinateS10_5,
    shift: u8,
    low: TileCoordinate,
    high: TileCoordinate,
    mode: TileAddressMode,
    mask: u8,
) -> AxisSample {
    debug_assert!(shift <= 15);

    let raw = i64::from(coordinate.raw());
    let shifted = match shift {
        0 => raw,
        1..=10 => raw >> shift,
        11..=15 => raw * (1_i64 << (16 - shift)),
        _ => unreachable!("G_SETTILE shift is a four-bit field"),
    };
    if let Some(clamp) = ReversedClamp::from_tile(axis, low, high, mode, mask) {
        return clamp.sample(shifted);
    }
    let origin = i64::from(low.raw()) * TILE_TO_TEXEL_FRACTION_SCALE;
    let relative = shifted - origin;
    let base = relative.div_euclid(TEXEL_FRACTION_SCALE);
    AxisSample {
        taps: [base, base + 1].map(|coord| address_axis_texel(coord, low, high, mode, mask)),
        fraction: relative.rem_euclid(TEXEL_FRACTION_SCALE) as u8,
    }
}

#[inline]
fn address_axis_texel(
    coordinate: i64,
    low: TileCoordinate,
    high: TileCoordinate,
    mode: TileAddressMode,
    mask: u8,
) -> u16 {
    debug_assert!(mask <= 15);

    let clamps = mask == 0 || mode.clamp();
    let coordinate = if clamps && high.integer() >= low.integer() {
        let dimension = i64::from(high.integer() - low.integer() + 1);
        coordinate.clamp(0, dimension - 1)
    } else {
        coordinate
    };

    if mask == 0 {
        return coordinate as u16;
    }

    let low_mask = (1_i64 << mask) - 1;
    let addressed = if mode.mirror() && coordinate & (1_i64 << mask) != 0 {
        (!coordinate) & low_mask
    } else {
        coordinate & low_mask
    };
    addressed as u16
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ImageFormat, PixelSize, TmemSnapshotIdentity, TmemWordAddress};

    struct FilterFixture(PhysicalTmemState);

    impl TmemByteSource for FilterFixture {
        fn snapshot(&self) -> TmemSnapshotIdentity {
            self.0.snapshot()
        }

        fn valid_byte(&self, address: u16) -> Option<u8> {
            Some(match address {
                // I8, one TMEM word per row. Odd-row word exchange maps
                // row-one columns zero and one to physical bytes 12 and 13.
                0 => 0,
                1 => 64,
                12 => 128,
                13 => 255,
                _ => 0,
            })
        }
    }

    struct InvalidCornerFixture {
        source: FilterFixture,
        invalid_address: u16,
    }

    impl TmemByteSource for InvalidCornerFixture {
        fn snapshot(&self) -> TmemSnapshotIdentity {
            self.source.snapshot()
        }

        fn valid_byte(&self, address: u16) -> Option<u8> {
            (address != self.invalid_address).then(|| {
                self.source
                    .valid_byte(address)
                    .expect("fixture byte is valid")
            })
        }
    }

    fn coordinate(raw: u16) -> TileCoordinate {
        TileCoordinate::try_new(raw).unwrap()
    }

    fn mode(mirror: bool, clamp: bool) -> TileAddressMode {
        TileAddressMode::from_wire(u8::from(mirror) | (u8::from(clamp) << 1))
    }

    #[allow(clippy::too_many_arguments)]
    fn tile(
        s_mode: TileAddressMode,
        mask_s: u8,
        shift_s: u8,
        t_mode: TileAddressMode,
        mask_t: u8,
        shift_t: u8,
    ) -> TileDescriptor {
        TileDescriptor::from_wire(
            ImageFormat::Intensity,
            PixelSize::Bits8,
            1,
            TmemWordAddress::try_new(0).unwrap(),
            0,
            t_mode,
            mask_t,
            shift_t,
            s_mode,
            mask_s,
            shift_s,
        )
    }

    fn size(low_s: u16, low_t: u16, high_s: u16, high_t: u16) -> TileSize {
        TileSize::from_wire(
            coordinate(low_s),
            coordinate(low_t),
            coordinate(high_s),
            coordinate(high_t),
        )
    }

    fn request(s: i16, t: i16, parity: TmemFirstRowParity) -> PointSampleRequest {
        PointSampleRequest::new(
            PointSampleCoordinates::new(
                TextureCoordinateS10_5::from_raw(s),
                TextureCoordinateS10_5::from_raw(t),
            ),
            parity,
        )
    }

    #[test]
    fn production_sampler_selects_point_three_nearest_average_and_reserved_lanes() {
        let source = FilterFixture(PhysicalTmemState::try_new().unwrap());
        let tile = tile(mode(false, false), 1, 0, mode(false, false), 1, 0);
        let size = size(0, 0, 4, 4);
        let center_request = request(8, 8, TmemFirstRowParity::Even);
        let sample = |filter| {
            sample_texture(
                &source,
                tile,
                size,
                center_request,
                TextureLutMode::Disabled,
                filter,
            )
        };
        let prepared_sample = |filter| {
            PreparedTextureSampler::try_new(tile, size, TextureLutMode::Disabled, filter)
                .and_then(|sampler| sampler.bind(&source).sample(center_request))
        };

        assert_eq!(sample(TextureFilter::Point), Ok([0, 0, 0, 0]));
        // sf=tf=8/32: 0 + 1/4*(64-0) + 1/4*(128-0) = 48.
        assert_eq!(sample(TextureFilter::Bilinear), Ok([48, 48, 48, 48]));
        // Real silicon `MID_TEXEL` (`TextureFilter::Average`) uses 3-point
        // bilinear away from `(0.5, 0.5)` and 4-corner average only at exact
        // `(16, 16)` (`(0.5, 0.5)`).
        assert_eq!(sample(TextureFilter::Average), Ok([48, 48, 48, 48]));
        let midpoint_request = request(16, 16, TmemFirstRowParity::Even);
        assert_eq!(
            sample_texture(
                &source,
                tile,
                size,
                midpoint_request,
                TextureLutMode::Disabled,
                TextureFilter::Average,
            ),
            Ok([112, 112, 112, 112])
        );
        assert_eq!(
            sample_texture(
                &source,
                tile,
                size,
                midpoint_request,
                TextureLutMode::Disabled,
                TextureFilter::Bilinear,
            ),
            Ok([96, 96, 96, 96])
        );
        assert_eq!(
            PreparedTextureSampler::try_new(
                tile,
                size,
                TextureLutMode::Disabled,
                TextureFilter::Average,
            )
            .and_then(|sampler| sampler.bind(&source).sample(midpoint_request)),
            Ok([112, 112, 112, 112])
        );
        assert_eq!(
            sample(TextureFilter::Reserved),
            Err(TextureSampleError::ReservedFilter)
        );
        for filter in [
            TextureFilter::Point,
            TextureFilter::Bilinear,
            TextureFilter::Average,
            TextureFilter::Reserved,
        ] {
            assert_eq!(prepared_sample(filter), sample(filter), "filter {filter:?}");
        }
        for s in 0..32 {
            for t in 0..32 {
                let request = request(s, t, TmemFirstRowParity::Even);
                for filter in [
                    TextureFilter::Point,
                    TextureFilter::Bilinear,
                    TextureFilter::Average,
                ] {
                    let generic = sample_texture(
                        &source,
                        tile,
                        size,
                        request,
                        TextureLutMode::Disabled,
                        filter,
                    );
                    let prepared = PreparedTextureSampler::try_new(
                        tile,
                        size,
                        TextureLutMode::Disabled,
                        filter,
                    )
                    .and_then(|sampler| sampler.bind(&source).sample(request));
                    assert_eq!(prepared, generic, "s={s} t={t} filter={filter:?}");
                }
            }
        }
    }

    #[test]
    fn three_nearest_reads_only_the_selected_triangle_corners() {
        let tile = tile(mode(false, false), 1, 0, mode(false, false), 1, 0);
        let size = size(0, 0, 4, 4);
        // The unselected corner holds a poison byte: a bilinear sample that
        // never reads it equals the clean fixture's, while the average
        // filter, which reads all four corners, sees it.
        struct PoisonCornerFixture {
            source: FilterFixture,
            poisoned_address: u16,
        }
        impl TmemByteSource for PoisonCornerFixture {
            fn snapshot(&self) -> TmemSnapshotIdentity {
                self.source.snapshot()
            }
            fn valid_byte(&self, address: u16) -> Option<u8> {
                if address == self.poisoned_address {
                    Some(0x5a)
                } else {
                    self.source.valid_byte(address)
                }
            }
        }
        let clean = FilterFixture(PhysicalTmemState::try_new().unwrap());
        let sample = |source: &dyn TmemByteSource, request, filter| {
            sample_texture(source, tile, size, request, TextureLutMode::Disabled, filter)
        };
        for (request, poisoned_address) in [
            (request(8, 8, TmemFirstRowParity::Even), 13),
            (request(24, 24, TmemFirstRowParity::Even), 0),
        ] {
            let source = PoisonCornerFixture {
                source: FilterFixture(PhysicalTmemState::try_new().unwrap()),
                poisoned_address,
            };
            let generic = sample(&source, request, TextureFilter::Bilinear);
            let prepared = PreparedTextureSampler::try_new(
                tile,
                size,
                TextureLutMode::Disabled,
                TextureFilter::Bilinear,
            )
            .and_then(|sampler| sampler.bind(&source).sample(request));
            assert_eq!(prepared, generic);
            assert_eq!(
                generic,
                sample(&clean, request, TextureFilter::Bilinear),
                "unused address {poisoned_address} was read"
            );
            assert_eq!(
                sample(&source, request, TextureFilter::Average),
                sample(&clean, request, TextureFilter::Average),
                "off-center MID_TEXEL must not read the unselected fourth corner"
            );
        }
        // At exact `(0.5, 0.5)`, `TextureFilter::Average` DOES average all four corners.
        for poisoned_address in [0u16, 1, 12, 13] {
            let source = PoisonCornerFixture {
                source: FilterFixture(PhysicalTmemState::try_new().unwrap()),
                poisoned_address,
            };
            let midpoint = request(16, 16, TmemFirstRowParity::Even);
            assert_ne!(
                sample(&source, midpoint, TextureFilter::Average),
                sample(&clean, midpoint, TextureFilter::Average),
                "midpoint MID_TEXEL must observe corner address {poisoned_address}"
            );
        }
    }

    #[test]
    fn three_nearest_reads_an_unwritten_corner_as_power_on_zero() {
        // A 1:1 bilinear texrect over a tile loaded exactly to its last row
        // or column fetches the next row/column at zero weight. Corner bytes
        // (`FilterFixture`): upper-left 0, upper-right 1, lower-left 12.
        // Under a nonzero weight the unwritten corner contributes zero: with
        // every byte written (0, 8) is 32 and (8, 0) is 16.
        let tile = tile(mode(false, false), 1, 0, mode(false, false), 1, 0);
        let size = size(0, 0, 4, 4);
        for (s, t, invalid_address, expected) in [
            (0, 0, 1, Ok([0; 4])),
            (0, 0, 12, Ok([0; 4])),
            (0, 8, 1, Ok([32; 4])),
            (8, 0, 12, Ok([16; 4])),
            // On the diagonal the base corner's weight is zero:
            // (16 * 64 + 16 * 128 + 16) >> 5 = 96.
            (16, 16, 0, Ok([96; 4])),
            (0, 0, 0, Ok([0; 4])),
            (0, 8, 12, Ok([0; 4])),
            (8, 0, 1, Ok([0; 4])),
        ] {
            let source = InvalidCornerFixture {
                source: FilterFixture(PhysicalTmemState::try_new().unwrap()),
                invalid_address,
            };
            let request = request(s, t, TmemFirstRowParity::Even);
            let generic = sample_texture(
                &source,
                tile,
                size,
                request,
                TextureLutMode::Disabled,
                TextureFilter::Bilinear,
            );
            let prepared = PreparedTextureSampler::try_new(
                tile,
                size,
                TextureLutMode::Disabled,
                TextureFilter::Bilinear,
            )
            .and_then(|sampler| sampler.bind(&source).sample(request));
            assert_eq!(generic, expected, "s={s} t={t} invalid={invalid_address}");
            assert_eq!(prepared, expected, "s={s} t={t} invalid={invalid_address}");
        }

        // The skipped zero-weight read must not be cached: the same unwritten
        // texel under a nonzero weight, through the same bound sampler, reads
        // its power-on zero rather than a remembered value.
        let source = InvalidCornerFixture {
            source: FilterFixture(PhysicalTmemState::try_new().unwrap()),
            invalid_address: 12,
        };
        let sampler = PreparedTextureSampler::try_new(
            tile,
            size,
            TextureLutMode::Disabled,
            TextureFilter::Bilinear,
        )
        .unwrap();
        let mut bound = sampler.bind(&source);
        assert_eq!(
            bound.sample(request(0, 0, TmemFirstRowParity::Even)),
            Ok([0; 4])
        );
        assert_eq!(
            bound.sample(request(0, 8, TmemFirstRowParity::Even)),
            Ok([0; 4])
        );
    }

    #[test]
    fn prepared_sampler_cache_collisions_reread_the_named_texel() {
        struct AddressFixture(PhysicalTmemState);

        impl TmemByteSource for AddressFixture {
            fn snapshot(&self) -> TmemSnapshotIdentity {
                self.0.snapshot()
            }

            fn valid_byte(&self, address: u16) -> Option<u8> {
                Some(address as u8)
            }
        }

        let source = AddressFixture(PhysicalTmemState::try_new().unwrap());
        let tile = tile(mode(false, false), 4, 0, mode(false, false), 4, 0);
        let size = size(0, 0, 60, 60);
        let requests = [
            request(8, 8, TmemFirstRowParity::Even),
            request(264, 264, TmemFirstRowParity::Even),
            request(8, 8, TmemFirstRowParity::Even),
        ];
        for filter in [
            TextureFilter::Point,
            TextureFilter::Bilinear,
            TextureFilter::Average,
        ] {
            let sampler = PreparedTextureSampler::try_new(
                tile,
                size,
                TextureLutMode::Disabled,
                filter,
            )
            .unwrap();
            let mut bound = sampler.bind(&source);
            for request in requests {
                assert_eq!(
                    bound.sample(request),
                    sample_texture(
                        &source,
                        tile,
                        size,
                        request,
                        TextureLutMode::Disabled,
                        filter,
                    )
                );
            }
        }
    }

    #[test]
    fn prepared_sampler_cache_tag_preserves_every_address_field() {
        // The addressing path never produces a column/row above the 15-bit
        // limit, so every in-range texel gets a tag that distinguishes each
        // field and a hit is never a false alias.
        let base = AddressedTmemTexel::new(0, 0, TmemFirstRowParity::Even);
        let column = AddressedTmemTexel::new(1, 0, TmemFirstRowParity::Even);
        let row = AddressedTmemTexel::new(0, 1, TmemFirstRowParity::Even);
        let parity = AddressedTmemTexel::new(0, 0, TmemFirstRowParity::Odd);

        let base_tag = prepared_texel_cache_tag(base).expect("in-range texel");
        assert_ne!(
            base_tag,
            prepared_texel_cache_tag(column).expect("in-range texel")
        );
        assert_ne!(
            base_tag,
            prepared_texel_cache_tag(row).expect("in-range texel")
        );
        assert_ne!(
            base_tag,
            prepared_texel_cache_tag(parity).expect("in-range texel")
        );

        // A genuine slot collision (column 1 << COLUMN_BITS folds onto the base
        // slot) must carry a different tag: collision can only reread, never alias.
        let colliding = AddressedTmemTexel::new(
            1 << PREPARED_TEXEL_CACHE_COLUMN_BITS,
            0,
            TmemFirstRowParity::Even,
        );
        assert_eq!(
            prepared_texel_cache_index(base),
            prepared_texel_cache_index(colliding)
        );
        assert_ne!(
            base_tag,
            prepared_texel_cache_tag(colliding).expect("in-range texel")
        );

        // An out-of-range texel bypasses the cache instead of risking a tag
        // collision, and never panics.
        assert_eq!(
            prepared_texel_cache_tag(AddressedTmemTexel::new(
                PREPARED_TEXEL_CACHE_AXIS_LIMIT + 1,
                0,
                TmemFirstRowParity::Even
            )),
            None
        );
        assert_eq!(
            prepared_texel_cache_tag(AddressedTmemTexel::new(
                0,
                PREPARED_TEXEL_CACHE_AXIS_LIMIT + 1,
                TmemFirstRowParity::Even
            )),
            None
        );
    }

    #[test]
    fn prepared_texel_cache_entry_is_eight_bytes() {
        assert_eq!(std::mem::size_of::<PreparedTexelCacheEntry>(), 8);
    }

    #[test]
    fn prepared_relative_fraction_replaces_euclidean_division_exactly() {
        // `>> 5` is floor division and `& 31` the nonnegative remainder for the
        // positive divisor 32, so they equal `div_euclid`/`rem_euclid` over
        // every i64. Pin that across the sign, zero, magnitude, and type edges
        // plus a dense sweep of the reachable post-shift range.
        for relative in [
            0i64,
            1,
            -1,
            31,
            32,
            33,
            -31,
            -32,
            -33,
            63,
            64,
            65,
            -63,
            -64,
            -65,
            i64::from(i16::MIN),
            i64::from(i16::MAX),
            i64::MIN,
            i64::MAX,
            -1_081_336,
            1_048_544,
        ] {
            assert_eq!(
                relative >> TEXEL_FRACTION_BITS,
                relative.div_euclid(TEXEL_FRACTION_SCALE),
                "base texel at {relative}"
            );
            assert_eq!(
                (relative & (TEXEL_FRACTION_SCALE - 1)) as u8,
                relative.rem_euclid(TEXEL_FRACTION_SCALE) as u8,
                "fraction at {relative}"
            );
        }
        for relative in -1_100_000i64..=1_100_000 {
            assert_eq!(relative >> TEXEL_FRACTION_BITS, relative.div_euclid(TEXEL_FRACTION_SCALE));
            assert_eq!(
                (relative & (TEXEL_FRACTION_SCALE - 1)) as u8,
                relative.rem_euclid(TEXEL_FRACTION_SCALE) as u8
            );
        }
    }

    fn corner_coordinates(cell: AddressedTextureCell) -> [(u16, u16); 4] {
        cell.corners().map(|corner| (corner.column(), corner.row()))
    }

    #[test]
    fn coordinate_and_request_preserve_raw_values_and_explicit_parity() {
        for raw in [i16::MIN, -33, -32, -31, -1, 0, 1, 31, 32, 33, i16::MAX] {
            assert_eq!(TextureCoordinateS10_5::from_raw(raw).raw(), raw);
        }
        let coordinates = PointSampleCoordinates::new(
            TextureCoordinateS10_5::from_raw(-33),
            TextureCoordinateS10_5::from_raw(65),
        );
        let request = PointSampleRequest::new(coordinates, TmemFirstRowParity::Odd);
        assert_eq!(request.coordinates(), coordinates);
        assert_eq!(request.coordinates().s().raw(), -33);
        assert_eq!(request.coordinates().t().raw(), 65);
        assert_eq!(request.first_row_parity(), TmemFirstRowParity::Odd);
    }

    #[test]
    fn all_shift_encodings_apply_before_origin_subtraction() {
        let positive = [
            (0, 0),
            (1, 32_767),
            (2, 32_766),
            (3, 32_766),
            (4, 32_766),
            (5, 32_766),
            (6, 32_766),
            (7, 32_766),
            (8, 32_766),
            (9, 32_766),
            (10, 32_766),
            (11, 62),
            (12, 30),
            (13, 14),
            (14, 6),
            (15, 2),
        ];
        for (shift, expected) in positive {
            let addressed = address_point_texel(
                tile(mode(false, false), 15, shift, mode(false, false), 1, 0),
                size(8, 0, 0, 0),
                request(64, 0, TmemFirstRowParity::Even),
            );
            assert_eq!(addressed.column(), expected, "shift {shift}");
        }

        let negative = [
            (0, 32_765),
            (1, 32_766),
            (2, 32_767),
            (3, 32_767),
            (4, 32_767),
            (5, 32_767),
            (6, 32_767),
            (7, 32_767),
            (8, 32_767),
            (9, 32_767),
            (10, 32_767),
            (11, 32_703),
            (12, 32_735),
            (13, 32_751),
            (14, 32_759),
            (15, 32_763),
        ];
        for (shift, expected) in negative {
            let addressed = address_point_texel(
                tile(mode(false, false), 15, shift, mode(false, false), 1, 0),
                size(0, 0, 0, 0),
                request(-65, 0, TmemFirstRowParity::Even),
            );
            assert_eq!(addressed.column(), expected, "negative shift {shift}");
        }
    }

    /// At the right edge one texel beyond the loaded row, clamp selects
    /// the final texel and wrapping at the row width selects the first.
    /// See the paired `gen-texrect-right-edge-overread-{clamp,wrap}` cases.
    ///
    /// A four-texel row (`low_s = 0`, `high_s = 3` texels, i.e. `3 << 2` in
    /// S10.2) sampled at S10.5 coordinate `4 << 5 = 128` -- integer texel 4,
    /// one past the loaded `[0, 3]` extent:
    /// - CLAMP (`mask_s == 0`) must clamp to the last loaded texel, column 3.
    /// - WRAP (`mask_s == 2`, non-clamp mode) must wrap to column 0.
    ///
    /// Neither is a read past the loaded extent: the address never lands on
    /// texel 4.
    #[test]
    fn right_edge_one_past_extent_addresses_within_the_loaded_row() {
        // high_s = 3 texels << 2 = 12 (S10.2); a four-texel row [0, 3].
        let four_texel_row = size(0, 0, 3 << 2, 0);
        // S10.5 coordinate at the over-wide rightmost column: texel index 4.
        let past_extent = 4i16 << 5;
        let t_center = 0i16;

        // CLAMP: mask_s == 0 forces the clamp arm regardless of mode.
        let clamp_tile = tile(mode(false, false), 0, 0, mode(false, false), 0, 0);
        let clamped = address_point_texel(
            clamp_tile,
            four_texel_row,
            request(past_extent, t_center, TmemFirstRowParity::Even),
        );
        assert_eq!(
            clamped.column(),
            3,
            "clamp must pin the rightmost over-wide column to the last loaded texel, not texel 4"
        );

        // WRAP: mask_s == 2 addresses [0, 3]; texel 4 wraps to column 0.
        let wrap_tile = tile(mode(false, false), 2, 0, mode(false, false), 2, 0);
        let wrapped = address_point_texel(
            wrap_tile,
            four_texel_row,
            request(past_extent, t_center, TmemFirstRowParity::Even),
        );
        assert_eq!(
            wrapped.column(),
            0,
            "wrap must fold the rightmost over-wide column back to texel 0, not read texel 4"
        );
    }

    #[test]
    fn origin_and_negative_fraction_use_exact_integer_floor() {
        let tile = tile(mode(false, false), 4, 0, mode(false, false), 4, 0);
        let size = size(3, 5, 0, 0);
        let cases = [
            ((23, 39), (15, 15)),
            ((24, 40), (0, 0)),
            ((55, 71), (0, 0)),
            ((56, 72), (1, 1)),
        ];
        for ((s, t), expected) in cases {
            let addressed =
                address_point_texel(tile, size, request(s, t, TmemFirstRowParity::Even));
            assert_eq!((addressed.column(), addressed.row()), expected);
        }
    }

    #[test]
    fn centered_cell_exposes_literal_fractions_corners_and_parity() {
        let cell = address_texture_cell(
            tile(mode(false, false), 0, 0, mode(false, false), 0, 0),
            size(0, 0, 4, 4),
            request(16, 16, TmemFirstRowParity::Odd),
        );
        assert_eq!(cell.fractions().s_five_bit(), 16);
        assert_eq!(cell.fractions().t_five_bit(), 16);
        assert_eq!(corner_coordinates(cell), [(0, 0), (0, 1), (1, 0), (1, 1)]);
        for corner in [
            TextureCellCorner::UpperLeft,
            TextureCellCorner::LowerLeft,
            TextureCellCorner::UpperRight,
            TextureCellCorner::LowerRight,
        ] {
            assert_eq!(
                cell.corner(corner).first_row_parity(),
                TmemFirstRowParity::Odd
            );
        }
        assert_eq!(TextureCellCorner::UpperLeft.to_string(), "upper-left");
        assert_eq!(TextureCellCorner::LowerRight.to_string(), "lower-right");
    }

    #[test]
    fn cell_shift_precedes_fractional_origin_with_literal_result() {
        let cell = address_texture_cell(
            tile(mode(false, false), 0, 1, mode(false, false), 0, 15),
            size(2, 1, 20, 20),
            request(208, 40, TmemFirstRowParity::Even),
        );
        assert_eq!(
            (cell.fractions().s_five_bit(), cell.fractions().t_five_bit()),
            (24, 8)
        );
        assert_eq!(corner_coordinates(cell), [(2, 2), (2, 3), (3, 2), (3, 3)]);
    }

    #[test]
    fn negative_cell_uses_euclidean_fraction_then_wraps_each_corner() {
        let cell = address_texture_cell(
            tile(mode(false, false), 2, 0, mode(false, false), 2, 0),
            size(0, 0, 0, 0),
            request(-1, -33, TmemFirstRowParity::Even),
        );
        assert_eq!(
            (cell.fractions().s_five_bit(), cell.fractions().t_five_bit()),
            (31, 31)
        );
        assert_eq!(corner_coordinates(cell), [(3, 2), (3, 3), (0, 2), (0, 3)]);
    }

    #[test]
    fn mirror_and_fractional_clamp_preserve_duplicate_semantic_corners() {
        let mirrored = address_texture_cell(
            tile(mode(true, false), 2, 0, mode(true, false), 2, 0),
            size(0, 0, 0, 0),
            request(127, 128, TmemFirstRowParity::Even),
        );
        assert_eq!(
            corner_coordinates(mirrored),
            [(3, 3), (3, 2), (3, 3), (3, 2)]
        );

        let clamped = address_texture_cell(
            tile(mode(false, true), 2, 0, mode(false, false), 0, 0),
            size(3, 5, 12, 18),
            request(151, 167, TmemFirstRowParity::Even),
        );
        assert_eq!(
            (
                clamped.fractions().s_five_bit(),
                clamped.fractions().t_five_bit()
            ),
            (31, 31)
        );
        assert_eq!(corner_coordinates(clamped), [(3, 3); 4]);
    }

    #[test]
    fn mask_fifteen_cell_boundaries_have_literal_axis_and_joint_rows() {
        let axis_cases = [
            (-32_768, 4, [(32_767, 0), (32_767, 32_767)]),
            (-1, 0, [(32_767, 0), (0, 0)]),
        ];
        for (raw, low_raw, expected_pairs) in axis_cases {
            for (mirror_index, mirror) in [false, true].into_iter().enumerate() {
                let s_cell = address_texture_cell(
                    tile(mode(mirror, false), 15, 11, mode(false, false), 1, 0),
                    size(low_raw, 0, 0, 0),
                    request(raw, 0, TmemFirstRowParity::Even),
                );
                assert_eq!(
                    (
                        s_cell.corner(TextureCellCorner::UpperLeft).column(),
                        s_cell.corner(TextureCellCorner::UpperRight).column()
                    ),
                    expected_pairs[mirror_index]
                );

                let t_cell = address_texture_cell(
                    tile(mode(false, false), 1, 0, mode(mirror, false), 15, 11),
                    size(0, low_raw, 0, 0),
                    request(0, raw, TmemFirstRowParity::Even),
                );
                assert_eq!(
                    (
                        t_cell.corner(TextureCellCorner::UpperLeft).row(),
                        t_cell.corner(TextureCellCorner::LowerLeft).row()
                    ),
                    expected_pairs[mirror_index]
                );
            }
        }

        let wrapped_joint = address_texture_cell(
            tile(mode(false, false), 15, 11, mode(false, false), 15, 11),
            size(4, 0, 0, 0),
            request(-32_768, -1, TmemFirstRowParity::Odd),
        );
        assert_eq!(
            corner_coordinates(wrapped_joint),
            [(32_767, 32_767), (32_767, 0), (0, 32_767), (0, 0)]
        );

        let mirrored_joint = address_texture_cell(
            tile(mode(true, false), 15, 11, mode(true, false), 15, 11),
            size(4, 0, 0, 0),
            request(-32_768, -1, TmemFirstRowParity::Odd),
        );
        assert_eq!(corner_coordinates(mirrored_joint), [(32_767, 0); 4]);
    }

    #[test]
    fn point_address_is_the_cell_upper_left_for_literal_modes_shifts_and_parities() {
        for shift in 0..=15 {
            for parity in [TmemFirstRowParity::Even, TmemFirstRowParity::Odd] {
                let tile = tile(mode(true, false), 15, shift, mode(false, true), 2, shift);
                let size = size(3, 5, 12, 18);
                let request = request(-65, 167, parity);
                let point = address_point_texel(tile, size, request);
                let cell = address_texture_cell(tile, size, request);
                assert_eq!(point, cell.corner(TextureCellCorner::UpperLeft));
            }
        }

        let literal_cases = [
            (
                tile(mode(false, false), 1, 0, mode(false, false), 1, 0),
                size(0, 0, 0, 0),
                request(-1, 95, TmemFirstRowParity::Odd),
                AddressedTmemTexel::new(1, 0, TmemFirstRowParity::Odd),
            ),
            (
                tile(mode(true, false), 0, 0, mode(true, false), 0, 0),
                size(4, 8, 12, 20),
                request(-1024, 1024, TmemFirstRowParity::Even),
                AddressedTmemTexel::new(0, 3, TmemFirstRowParity::Even),
            ),
        ];
        for (tile, size, request, expected) in literal_cases {
            let point = address_point_texel(tile, size, request);
            let cell = address_texture_cell(tile, size, request);
            assert_eq!(point, expected);
            assert_eq!(cell.corner(TextureCellCorner::UpperLeft), expected);
        }
    }

    #[test]
    fn simultaneous_fractional_clamp_extents_select_both_exact_edges() {
        let clamped = tile(mode(false, true), 2, 0, mode(false, false), 0, 0);
        let fractional = size(3, 5, 12, 18);
        let cases = [
            ((23, 39), (0, 0)),
            ((24, 40), (0, 0)),
            ((56, 72), (1, 1)),
            ((120, 136), (3, 3)),
            ((151, 167), (3, 3)),
            ((152, 168), (3, 3)),
        ];
        for ((s, t), expected) in cases {
            let addressed =
                address_point_texel(clamped, fractional, request(s, t, TmemFirstRowParity::Even));
            assert_eq!(
                (addressed.column(), addressed.row()),
                expected,
                "raw S10.5=({s}, {t})"
            );
        }
    }

    #[test]
    fn implicit_and_explicit_clamp_precede_mirror_and_mask() {
        let implicit = tile(mode(true, false), 0, 0, mode(false, false), 1, 0);
        let extent = size(4, 0, 12, 0);
        assert_eq!(
            address_point_texel(
                implicit,
                extent,
                request(-1024, 0, TmemFirstRowParity::Even)
            )
            .column(),
            0
        );
        assert_eq!(
            address_point_texel(implicit, extent, request(1024, 0, TmemFirstRowParity::Even))
                .column(),
            2
        );

        let explicit = tile(mode(true, true), 2, 0, mode(false, false), 1, 0);
        assert_eq!(
            address_point_texel(
                explicit,
                size(0, 0, 44, 0),
                request(20 * 32, 0, TmemFirstRowParity::Even),
            )
            .column(),
            3,
            "clamp to texel 11 must occur before mask-2 mirror resolves it"
        );
    }

    #[test]
    fn literal_mask_one_and_two_boundaries_cover_s_t_and_joint_addressing() {
        let cases = [
            (1, -2, 0, 1),
            (1, -1, 1, 0),
            (1, 0, 0, 0),
            (1, 1, 1, 1),
            (1, 2, 0, 1),
            (1, 3, 1, 0),
            (1, 4, 0, 0),
            (1, 5, 1, 1),
            (2, -4, 0, 3),
            (2, -1, 3, 0),
            (2, 0, 0, 0),
            (2, 3, 3, 3),
            (2, 4, 0, 3),
            (2, 5, 1, 2),
            (2, 7, 3, 0),
            (2, 8, 0, 0),
            (2, 9, 1, 1),
        ];
        for (mask, texel, wrapped, mirrored) in cases {
            for (mirror, expected) in [(false, wrapped), (true, mirrored)] {
                let s_addressed = address_point_texel(
                    tile(mode(mirror, false), mask, 0, mode(false, false), 1, 0),
                    size(0, 0, 0, 0),
                    request(texel * 32, 0, TmemFirstRowParity::Even),
                );
                assert_eq!(
                    s_addressed.column(),
                    expected,
                    "S mask={mask} texel={texel} mirror={mirror}"
                );

                let t_addressed = address_point_texel(
                    tile(mode(false, false), 1, 0, mode(mirror, false), mask, 0),
                    size(0, 0, 0, 0),
                    request(0, texel * 32, TmemFirstRowParity::Even),
                );
                assert_eq!(
                    t_addressed.row(),
                    expected,
                    "T mask={mask} texel={texel} mirror={mirror}"
                );
            }
        }

        let joint_cases = [((-1, 4), (0, 3)), ((2, 5), (1, 2)), ((5, 9), (1, 1))];
        for ((s, t), expected) in joint_cases {
            let joint = address_point_texel(
                tile(mode(true, false), 1, 0, mode(true, false), 2, 0),
                size(0, 0, 0, 0),
                request(s * 32, t * 32, TmemFirstRowParity::Odd),
            );
            assert_eq!((joint.column(), joint.row()), expected);
            assert_eq!(joint.first_row_parity(), TmemFirstRowParity::Odd);
        }
    }

    #[test]
    fn mask_fifteen_literal_boundaries_cover_s_t_and_joint_addressing() {
        // Signed S10.5 cannot spell +32768. With shift 11, these literal
        // negative coordinates are the adjacent representatives around the
        // 32768 and 65536 boundaries in mask-15's 65536-texel period.
        let cases = [
            (-32_768, 4, 32_767, 32_767),
            (-32_768, 0, 0, 32_767),
            (-32_767, 0, 1, 32_766),
            (-1, 0, 32_767, 0),
            (0, 0, 0, 0),
            (1, 0, 1, 1),
        ];
        for (raw, low_raw, wrapped, mirrored) in cases {
            for (mirror, expected) in [(false, wrapped), (true, mirrored)] {
                let s_addressed = address_point_texel(
                    tile(mode(mirror, false), 15, 11, mode(false, false), 1, 0),
                    size(low_raw, 0, 0, 0),
                    request(raw, 0, TmemFirstRowParity::Even),
                );
                assert_eq!(
                    s_addressed.column(),
                    expected,
                    "S raw={raw} low={low_raw} mirror={mirror}"
                );

                let t_addressed = address_point_texel(
                    tile(mode(false, false), 1, 0, mode(mirror, false), 15, 11),
                    size(0, low_raw, 0, 0),
                    request(0, raw, TmemFirstRowParity::Even),
                );
                assert_eq!(
                    t_addressed.row(),
                    expected,
                    "T raw={raw} low={low_raw} mirror={mirror}"
                );
            }
        }

        let joint = address_point_texel(
            tile(mode(true, false), 15, 11, mode(true, false), 15, 11),
            size(0, 0, 0, 0),
            request(-32_767, -1, TmemFirstRowParity::Odd),
        );
        assert_eq!((joint.column(), joint.row()), (32_766, 0));
        assert_eq!(joint.first_row_parity(), TmemFirstRowParity::Odd);
    }

    fn assert_reversed_taps(is_t: bool, low: u16, mask: u8, mirror: bool, expected: [u16; 2]) {
        let state = PhysicalTmemState::try_new().unwrap();
        let plain = mode(false, false);
        let active = mode(mirror, true);
        let (desc, bounds) = if is_t {
            (tile(plain, 0, 0, active, mask, 0), size(0, low, 0, 0))
        } else {
            (tile(active, mask, 0, plain, 0, 0), size(low, 0, 0, 0))
        };
        let req = request(0, 0, TmemFirstRowParity::Even);
        let prepared = PreparedTextureSampler::try_new(
            desc,
            bounds,
            TextureLutMode::Disabled,
            TextureFilter::Average,
        )
        .unwrap();
        let bound = prepared.bind(&state);
        for point in [
            address_point_texel(desc, bounds, req),
            bound.address_point(req),
        ] {
            assert_eq!(if is_t { point.row() } else { point.column() }, expected[0]);
        }
        for cell in [
            address_texture_cell(desc, bounds, req),
            bound.address_cell(req),
        ] {
            let corners = corner_coordinates(cell);
            let taps = if is_t {
                [corners[0].1, corners[1].1]
            } else {
                [corners[0].0, corners[2].0]
            };
            assert_eq!(taps, expected, "low={low} mask={mask} mirror={mirror}");
        }
    }

    #[test]
    fn reversed_clamp_t_uses_low_byte_and_bounded_delta_after_masking() {
        assert_reversed_taps(true, 0xc00, 9, false, [0, 1]);
        assert_reversed_taps(true, 0xc04, 9, false, [255, 256]);
        assert_reversed_taps(true, 0x804, 9, false, [255, 0]);
        assert_reversed_taps(true, 0x804, 9, true, [255, 255]);
        assert_reversed_taps(true, 4, 11, false, [255, 0]);
        assert_reversed_taps(true, 4, 15, true, [255, 255]);
    }

    #[test]
    fn reversed_clamp_s_caps_wide_masks_before_wrapping() {
        for mask in 10..=15 {
            assert_reversed_taps(false, 4, mask, false, [1023, 0]);
        }
    }

    #[test]
    fn reversed_clamp_s_caps_wide_masks_before_mirroring() {
        for mask in 10..=15 {
            assert_reversed_taps(false, 4, mask, true, [1023, 1023]);
        }
    }

    #[test]
    fn reversed_clamp_selects_the_ten_bit_endpoint_before_masking_and_filtering() {
        // (low, high, shift, mask, mirror, raw S10.5, expected base, neighbor)
        // The high comparison includes both fractional endpoint bits.
        let cases = [
            (0xffc, 0, 0, 0, false, -1, 0, 1),
            (0xffc, 0, 0, 0, false, 0, 1, 2),
            (4, 0, 0, 0, false, 0, 1023, 1024),
            (0xffb, 7, 0, 0, false, 55, 0, 1),
            (0xffb, 7, 0, 0, false, 56, 3, 4),
            (0xfec, 4, 0, 0, false, 32, 6, 7),
            (0x474, 0xfc, 0, 0, false, 2015, 0, 1),
            (0x474, 0xfc, 0, 0, false, 2016, 802, 803),
            (0xfec, 4, 1, 2, false, 64, 2, 3),
            (0xfec, 4, 1, 2, true, 64, 1, 0),
            (0xfec, 4, 15, 0, false, 16, 6, 7),
            (0xfec, 4, 15, 0, false, 16384, 0, 1),
        ];
        let state = PhysicalTmemState::try_new().unwrap();
        for (low, high, shift, mask, mirror, raw, base, next) in cases {
            for s_axis in [true, false] {
                let active = mode(mirror, mask != 0);
                let plain = mode(false, false);
                let (desc, bounds, req, expected) = if s_axis {
                    (
                        tile(active, mask, shift, plain, 0, 0),
                        size(low, 0, high, 12),
                        request(raw, 16, TmemFirstRowParity::Even),
                        [(base, 0), (base, 1), (next, 0), (next, 1)],
                    )
                } else {
                    (
                        tile(plain, 0, 0, active, mask, shift),
                        size(0, low, 12, high),
                        request(16, raw, TmemFirstRowParity::Even),
                        match base {
                            1023 => [(0, 255), (0, 256), (1, 255), (1, 256)],
                            802 => [(0, 34), (0, 35), (1, 34), (1, 35)],
                            _ => [(0, base), (0, next), (1, base), (1, next)],
                        },
                    )
                };
                let prepared = PreparedTextureSampler::try_new(
                    desc,
                    bounds,
                    TextureLutMode::Disabled,
                    TextureFilter::Bilinear,
                )
                .unwrap();
                let bound = prepared.bind(&state);
                for point in [
                    address_point_texel(desc, bounds, req),
                    bound.address_point(req),
                ] {
                    assert_eq!((point.column(), point.row()), expected[0]);
                }
                for cell in [
                    address_texture_cell(desc, bounds, req),
                    bound.address_cell(req),
                ] {
                    assert_eq!(corner_coordinates(cell), expected);
                    assert_eq!(
                        (cell.fractions().s_five_bit(), cell.fractions().t_five_bit()),
                        if s_axis { (0, 16) } else { (16, 0) }
                    );
                }
            }
        }
    }

    #[test]
    fn masked_axis_with_clamp_off_ignores_reversed_extent() {
        let reversed = size(12, 0, 4, 0);
        let addressed = address_point_texel(
            tile(mode(false, false), 2, 0, mode(false, false), 1, 0),
            reversed,
            request(3 * 32, 0, TmemFirstRowParity::Odd),
        );
        assert_eq!(addressed.column(), 0);
        assert_eq!(addressed.first_row_parity(), TmemFirstRowParity::Odd);

        let cell = address_texture_cell(
            tile(mode(false, false), 2, 0, mode(false, false), 3, 0),
            size(12, 12, 4, 4),
            request(143, 79, TmemFirstRowParity::Odd),
        );
        assert_eq!(
            (cell.fractions().s_five_bit(), cell.fractions().t_five_bit()),
            (15, 15)
        );
        assert_eq!(corner_coordinates(cell), [(1, 7), (1, 0), (2, 7), (2, 0)]);
        assert_eq!(
            cell.corner(TextureCellCorner::LowerRight)
                .first_row_parity(),
            TmemFirstRowParity::Odd
        );
    }

    #[test]
    fn reversed_clamp_preserves_physical_read_errors() {
        let state = PhysicalTmemState::try_new().unwrap();
        let desc = TileDescriptor::from_wire(
            ImageFormat::ColorIndex,
            PixelSize::Bits32,
            1,
            TmemWordAddress::try_new(0).unwrap(),
            0,
            mode(false, false),
            0,
            0,
            mode(false, false),
            0,
            0,
        );
        let bounds = size(4, 4, 0, 0);
        let req = request(0, 0, TmemFirstRowParity::Even);
        let source = PhysicalTexelReadError::Indexed(
            crate::tmem::IndexedTexelResolveError::UnsupportedIndexSize {
                size: PixelSize::Bits32,
            },
        );
        let point = sample_committed_point(&state, desc, bounds, req, TextureLutMode::Disabled)
            .unwrap_err();
        assert_eq!(point, PointSampleError::Read(source));
        assert!(std::error::Error::source(&point).is_some());
        let cell =
            gather_committed_texture_cell(&state, desc, bounds, req, TextureLutMode::Disabled)
                .unwrap_err();
        assert_eq!(
            cell,
            TextureCellSampleError::Read {
                corner: TextureCellCorner::UpperLeft,
                source
            }
        );
        assert!(std::error::Error::source(&cell).is_some());
    }

    #[test]
    fn an_unwritten_direct_byte_reads_power_on_zero_without_touching_state() {
        let state = PhysicalTmemState::try_new().unwrap();
        let observe = |state: &PhysicalTmemState| {
            (
                (0_u16..4096)
                    .map(|address| state.valid_byte(address))
                    .collect::<Vec<_>>(),
                (0_u16..4096)
                    .map(|address| state.byte_is_valid(address))
                    .collect::<Vec<_>>(),
                (0_u16..4096)
                    .map(|address| state.last_touched_generation(address))
                    .collect::<Vec<_>>(),
                state.generation(),
                state.last_load_epoch(),
                state.identity(),
            )
        };
        let before = observe(&state);
        assert_eq!(
            sample_committed_point(
                &state,
                tile(mode(false, false), 0, 0, mode(false, false), 0, 0),
                size(0, 0, 0, 0),
                request(0, 0, TmemFirstRowParity::Odd),
                TextureLutMode::Disabled,
            )
            .map(|sample| sample.texel().rgba8888()),
            Ok([0; 4])
        );
        assert!(gather_committed_texture_cell(
            &state,
            tile(mode(false, false), 0, 0, mode(false, false), 0, 0),
            size(0, 0, 4, 4),
            request(0, 0, TmemFirstRowParity::Odd),
            TextureLutMode::Disabled,
        )
        .is_ok());
        assert_eq!(observe(&state), before);
    }

    #[test]
    fn three_nearest_filter_selects_lower_left_and_upper_right_triangles() {
        let corners = |value: u8| [value; 4];
        let c_ul = corners(100);
        let c_ur = corners(150);
        let c_ll = corners(50);
        let c_lr = corners(200);

        // sf+tf=16 <= 32 selects the lower-left triangle:
        // value = 100*32 + 8*(150-100) + 8*(50-100) = 3200 + 400 - 400 = 3200
        // result = round(3200/32) = 100
        assert_eq!(
            filter_three_nearest([c_ul, c_ur, c_ll, c_lr], 8, 8),
            corners(100)
        );

        // sf+tf=48 > 32 selects the upper-right triangle:
        // value = 200*32 + 8*(50-200) + 8*(150-200) = 6400 - 1200 - 400 = 4800
        // result = round(4800/32) = 150
        assert_eq!(
            filter_three_nearest([c_ul, c_ur, c_ll, c_lr], 24, 24),
            corners(150)
        );
    }

    #[test]
    fn three_nearest_filter_matches_the_reference_lane_across_every_fraction_and_seed() {
        let mut lower_half = 0usize;
        let mut upper_half = 0usize;
        for seed in 0..=255u16 {
            let values = [
                seed as u8,
                seed.wrapping_mul(73).wrapping_add(19) as u8,
                seed.wrapping_mul(151).wrapping_add(41) as u8,
                seed.wrapping_mul(211).wrapping_add(97) as u8,
            ];
            // fn64-render-reference's `[c00, c10, c01, c11]` order: this
            // sweep drives `filter_three_nearest` directly in that already-
            // remapped order, matching filter_three_nearest_committed_cell's
            // own corner remap under test elsewhere.
            let [c00, c10, c01, c11] = values.map(|value| [value; 4]);
            for sf in 0..32i64 {
                for tf in 0..32i64 {
                    let [c00f, c10f, c01f, c11f] = values.map(f32::from);
                    let sf_float = sf as f32 / 32.0;
                    let tf_float = tf as f32 / 32.0;
                    let expected = if sf + tf <= 32 {
                        lower_half += 1;
                        c00f + sf_float * (c10f - c00f) + tf_float * (c01f - c00f)
                    } else {
                        upper_half += 1;
                        c11f + (1.0 - sf_float) * (c01f - c11f) + (1.0 - tf_float) * (c10f - c11f)
                    }
                    .round()
                    .clamp(0.0, 255.0) as u8;
                    assert_eq!(
                        filter_three_nearest([c00, c10, c01, c11], sf, tf),
                        [expected; 4],
                        "seed={seed} sf={sf}/32 tf={tf}/32"
                    );
                }
            }
        }
        assert_eq!((lower_half, upper_half), (143_104, 119_040));
    }

    #[test]
    fn hw3b_average_filter_uses_four_corner_average_only_at_exact_half_half() {
        // FilterFixture has corners (0, 64, 128, 255): 4-corner average is
        // (0 + 64 + 128 + 255 + 2) / 4 = 112, whereas 3-point bilinear at
        // (16, 16) is (64 + 128) / 2 = 96.
        let source = FilterFixture(PhysicalTmemState::try_new().unwrap());
        let tile = tile(mode(false, false), 1, 0, mode(false, false), 1, 0);
        let size = size(0, 0, 4, 4);
        let prepared_avg = PreparedTextureSampler::try_new(
            tile,
            size,
            TextureLutMode::Disabled,
            TextureFilter::Average,
        )
        .unwrap();
        let mut bound_avg = prepared_avg.bind(&source);

        for sf in 0..32i16 {
            for tf in 0..32i16 {
                let req = request(sf, tf, TmemFirstRowParity::Even);
                let generic_avg = sample_texture(
                    &source,
                    tile,
                    size,
                    req,
                    TextureLutMode::Disabled,
                    TextureFilter::Average,
                )
                .unwrap();
                let fast_avg = bound_avg.sample(req).unwrap();
                let bilerp = sample_texture(
                    &source,
                    tile,
                    size,
                    req,
                    TextureLutMode::Disabled,
                    TextureFilter::Bilinear,
                )
                .unwrap();
                let expected = if sf == 16 && tf == 16 {
                    [112; 4]
                } else {
                    bilerp
                };
                assert_eq!(
                    generic_avg, expected,
                    "generic MID_TEXEL mismatch at ({sf}/32, {tf}/32)"
                );
                assert_eq!(
                    fast_avg, expected,
                    "prepared MID_TEXEL mismatch at ({sf}/32, {tf}/32)"
                );
            }
        }
    }

    #[test]
    fn slice05b_sample_with_resolved_t_matches_sample_across_filters_and_row_fractions() {
        struct PatternSource {
            base: PhysicalTmemState,
            raw: [u8; 4096],
        }
        impl TmemByteSource for PatternSource {
            fn snapshot(&self) -> TmemSnapshotIdentity {
                self.base.snapshot()
            }
            fn valid_byte(&self, address: u16) -> Option<u8> {
                Some(self.raw[usize::from(address)])
            }
        }
        let mut raw = [0u8; 4096];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = ((i * 37 + 13) & 0xff) as u8;
        }
        let source = PatternSource {
            base: PhysicalTmemState::try_new().unwrap(),
            raw,
        };
        // 64-wide RGBA16 tile (16 words/row = 128 bytes/row, 32 rows = 4096 bytes)
        // exercises the 4x64 (256-entry) texel cache across full scanlines.
        let tile = TileDescriptor::from_wire(
            ImageFormat::Rgba,
            PixelSize::Bits16,
            16,
            TmemWordAddress::try_new(0).unwrap(),
            0,
            TileAddressMode::from_mirror_clamp(false, false),
            6,
            0,
            TileAddressMode::from_mirror_clamp(false, false),
            5,
            0,
        );
        let size = TileSize::from_coordinates(
            TileCoordinate::try_new(0).unwrap(),
            TileCoordinate::try_new(0).unwrap(),
            TileCoordinate::try_new(63 * 4).unwrap(),
            TileCoordinate::try_new(31 * 4).unwrap(),
        );
        for filter in [
            TextureFilter::Point,
            TextureFilter::Bilinear,
            TextureFilter::Average,
        ] {
            let prepared =
                PreparedTextureSampler::try_new(tile, size, TextureLutMode::Disabled, filter)
                    .unwrap();
            let mut oracle = prepared.bind(&source);
            let mut fast = prepared.bind(&source);
            for parity in [TmemFirstRowParity::Even, TmemFirstRowParity::Odd] {
                for t_raw in [0i16, 16, 24, 32, 48, 64, 95, 128] {
                    let t_coord = TextureCoordinateS10_5::from_raw(t_raw);
                    let row_t = fast.resolve_row_t(t_coord);
                    for col in 0..64i16 {
                        for frac in [0i16, 7, 16, 25] {
                            let s_coord = TextureCoordinateS10_5::from_raw(col * 32 + frac);
                            let req = PointSampleRequest::new(
                                PointSampleCoordinates::new(s_coord, t_coord),
                                parity,
                            );
                            let expected = oracle.sample(req).unwrap();
                            let actual = fast
                                .sample_with_resolved_t(s_coord, row_t, parity)
                                .unwrap();
                            assert_eq!(
                                actual, expected,
                                "mismatch filter={filter:?} parity={parity:?} s={} t={t_raw}",
                                col * 32 + frac
                            );
                        }
                    }
                }
            }
        }
    }
}

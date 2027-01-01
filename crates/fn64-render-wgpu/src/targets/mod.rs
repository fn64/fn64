//! Typed ownership for native color-target generations.
//!
//! The base types plan exact device-byte rows and admit a resident generation
//! only after the complete target range is structurally covered. Move-only
//! completed writes bind the target key, generation, and exact byte domain
//! before publication.
//!
//! Format and image-width semantics follow the public SGI *RDP Command
//! Summary* and libultra `gDPSetColorImage` documentation. RGBA5551 component
//! placement follows the public N64 programming/hardware documentation and
//! the already frozen M3.3a device-byte vector. No RT64 shader or runtime
//! implementation is copied into this mechanism.

use core::num::NonZeroUsize;
use std::sync::Arc;

use fn64_render_ir::{
    CompletedWrite, PhysicalAddress, PhysicalMemoryLayout, PhysicalRange, ResourceAccess,
    ResourceRegion, ValidationError,
};

use crate::{ColorImage, ImageFormat, PixelSize};

mod compute_batch;
mod fill;
mod fragment;
mod hidden_coverage;
mod oracle;
mod raw_triangle;
pub(crate) mod rdp_raster;
pub(crate) mod texrect;
mod triangle_pipeline;

pub(crate) use compute_batch::{
    ComputeRasterAdmissionRefusal, ComputeRasterBatch, ComputeRasterBatchBuilder,
    ComputeRasterDrawAdmission, ComputeRasterProgramKey,
};
#[cfg(test)]
pub(crate) use compute_batch::{
    FULL_COVERAGE_COMBINE_HIGH, FULL_COVERAGE_COMBINE_LOW, FULL_COVERAGE_OTHER_MODE_HIGH,
    FULL_COVERAGE_OTHER_MODE_LOW, HOT_COMBINE_HIGH, HOT_COMBINE_LOW, HOT_OTHER_MODE_HIGH,
    HOT_OTHER_MODE_LOW,
};
pub use fill::{resolve_fill_pixel_rectangle, FillExecutionError};
pub(crate) use fill::resolve_fill_bounds;
pub(crate) use texrect::ClippedPixelBounds;
#[cfg(test)]
pub(crate) use fill::decode_fill_cycle_pixel;
#[cfg(test)]
pub(crate) use fill::execute_fill_rectangle;
pub(crate) use fill::{
    execute_combined_fill_rectangle_with_depth, execute_fill_rectangle_owned, RectangleDepth,
};
#[cfg(test)]
pub(crate) use fragment::POWER_ON_NEUTRAL_TILE;
pub use fragment::{
    CombinerProgramCycles, TexrectBlendRegisters, TexrectExecutionError, TexrectShading,
    TexrectTileBinding, TexrectTileBindings,
};
#[cfg(test)]
pub(crate) use fragment::FragmentNoise;
pub(crate) use hidden_coverage::{
    ColorCoverageState, HiddenCoveragePublication, RdramHiddenCoverage,
};
#[cfg(test)]
pub(crate) use oracle::{pack_device_pixels, unpack_device_pixels};
pub use oracle::{DeviceColorBytes, Rgba8};
pub(crate) use raw_triangle::{
    band_pool, draw_census_enabled, execute_raw_triangle_with_tile_table, force_exact_stepping,
    parallel_raster_enabled, prepare_raw_triangle_strip, triangle_runs_lod_stage,
    PreparedRawTriangleStrip, PreparedTriangleDepthConfig, RawTriangleTexels, TriangleTileTable,
};
pub use raw_triangle::{DepthCell, DepthCellSource, DepthCells, RawTriangleDepth};
pub(crate) use texrect::{
    clip_texrect_pixel_bounds_for_cycle, execute_texture_rectangle_with_depth,
    prepare_texrect_strip, texrect_timing_census_enabled, PreparedRectDepthConfig,
    PreparedTexrectStrip,
};
#[cfg(test)]
pub(crate) use texrect::execute_texture_rectangle_owned;
pub use texrect::{RdpScissorRect, TexrectDraw};
pub(crate) use triangle_pipeline::{
    admitted_triangle_fixture, ComputeHotColorBatch, ComputeHotColorDispatch, GeometrySpanSeed,
    MotionScratchSpan,
    HostDepthCompare, HostDrawState, HostReplay, PresentationStatusCheck, ReplaySpan,
    ResolvedFragmentBlendParams, EMPTY_EXTRA_TRIANGLES, HOST_WORDS,
};
pub use triangle_pipeline::{
    ComputeCoverageTriangle, RasterVertex, TriangleDrawOutput, TriangleFixture,
    TrianglePipelineDeviceOutcome, TrianglePipelineError, TrianglePipelineRenderer,
    TriangleRasterParams, TriangleTargetExtent, UninitializedTrianglePipeline,
    TMEM_SAMPLE_STATUS_OK,
};
#[cfg(all(test, feature = "host-gpu-tests"))]
pub(crate) use triangle_pipeline::{
    take_recorded_host_color_variants_mask, HostColorVariant, TMEM_SAMPLE_STATUS_NO_TILE_BINDING,
};

/// Result of resolving and clipping a hardware primitive against its scissor
/// and target extent.
///
/// Separating `Empty` from `Err(...)` at the type level prevents valid
/// zero-pixel RDP commands (degenerate, reversed, or scissored-away
/// rectangles/triangles) from being misclassified as unimplemented features
/// or internal errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimitiveClip<T> {
    Visible(T),
    Empty,
}

impl<T> PrimitiveClip<T> {
    #[cfg(test)]
    #[track_caller]
    pub fn expect_visible(self, message: &str) -> T {
        match self {
            Self::Visible(value) => value,
            Self::Empty => panic!("{message}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColorTargetFormat {
    /// Programming Manual ch. 15, Fig. 15.5.4. The size field selects
    /// intensity storage independently of the color image format field.
    Index8,
    Rgba16,
    Rgba32,
}

impl ColorTargetFormat {
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Index8 => 1,
            Self::Rgba16 => 2,
            Self::Rgba32 => 4,
        }
    }

    pub fn try_from_rdp(format: ImageFormat, size: PixelSize) -> Result<Self, TargetError> {
        match (format, size) {
            (_, PixelSize::Bits8) => Ok(Self::Index8),
            (ImageFormat::Rgba, PixelSize::Bits16) => Ok(Self::Rgba16),
            (ImageFormat::Rgba, PixelSize::Bits32) => Ok(Self::Rgba32),
            _ => Err(TargetError::UnsupportedColorTargetFormat { format, size }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ColorTargetExtent {
    width: u32,
    height: u32,
}

impl ColorTargetExtent {
    pub fn try_new(width: u32, height: u32) -> Result<Self, TargetError> {
        if width == 0 || height == 0 {
            return Err(TargetError::ZeroExtent { width, height });
        }
        width
            .checked_mul(height)
            .ok_or(TargetError::ExtentOverflow { width, height })?;
        Ok(Self { width, height })
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    // Linear depth storage has no independent row stride. Keep the original
    // shape when possible so only complete attachments can enter GPU draws.
    fn linear_prefix(self, pixels: u32) -> Self {
        if pixels.is_multiple_of(self.width) {
            Self { width: self.width, height: pixels / self.width }
        } else {
            Self { width: pixels, height: 1 }
        }
    }

    pub const fn pixels(self) -> u32 {
        self.width * self.height
    }
}

/// Exclusive mutable view of a contiguous, exact row band of one color target.
#[cfg(test)]
pub(crate) struct ExactColorRowBandMut<'a> {
    key: ColorTargetKey,
    rows: std::ops::Range<u32>,
    bytes: &'a mut [u8],
    coverage: &'a mut [u8],
}

#[cfg(test)]
impl<'a> ExactColorRowBandMut<'a> {
    pub(crate) fn from_full(
        key: ColorTargetKey,
        rows: std::ops::Range<u32>,
        bytes: &'a mut [u8],
        coverage: &'a mut ColorCoverageState,
    ) -> Self {
        let height = key.extent().height();
        assert!(
            rows.start <= rows.end && rows.end <= height,
            "exact color row band {:?} lies outside target height {height}",
            rows
        );
        let start = rows.start;
        let end = rows.end;
        let width = key.extent().width() as usize;
        let row_bytes = width * key.format().bytes_per_pixel() as usize;
        assert_eq!(bytes.len(), key.range().len() as usize);
        let coverage = &mut coverage.cells_mut()[start as usize * width..end as usize * width];
        Self {
            key,
            rows: start..end,
            bytes: &mut bytes[start as usize * row_bytes..end as usize * row_bytes],
            coverage,
        }
    }

    pub(crate) fn from_exact_parts(
        key: ColorTargetKey,
        rows: std::ops::Range<u32>,
        bytes: &'a mut [u8],
        coverage: &'a mut [u8],
    ) -> Self {
        assert!(rows.start <= rows.end && rows.end <= key.extent().height());
        let expected = (rows.end - rows.start) as usize * key.extent().width() as usize;
        assert_eq!(coverage.len(), expected);
        assert!(coverage.iter().all(|count| (1..=8).contains(count)));
        assert_eq!(
            bytes.len(),
            expected * key.format().bytes_per_pixel() as usize
        );
        Self {
            key,
            rows,
            bytes,
            coverage,
        }
    }

    pub(crate) fn rows(&self) -> &std::ops::Range<u32> {
        &self.rows
    }

    pub(crate) const fn key(&self) -> ColorTargetKey {
        self.key
    }

    pub(crate) fn parts_mut(&mut self) -> (&mut [u8], &mut [u8], u32) {
        (self.bytes, self.coverage, self.rows.start)
    }
}

/// The rows each colour image keys past the host's configured height.
///
/// A colour image has no height on hardware: the RDP writes whatever rows
/// the scissor admits, and the VI reads as many rows as its Y scale and
/// window ask for. A hi-res game binds a 640x480 image under a 480-row
/// scissor while the host configures 240-row targets, so a key cut at the
/// configured height drops every row the VI reads below row 240.
///
/// An image keys the tallest row any draw into it has been scissored to,
/// never fewer than the configured height. The decoder records the rows here
/// as it plans each packet, and the executor reads them back from the
/// packet's carry-in, so both bind the same key. The rows stick to the image
/// across packets: a later packet that draws into it under a shorter scissor
/// (a HUD, one split-screen viewport) keys the same target and the same depth
/// extent instead of a shorter one that supersedes it. An image only ever
/// drawn within the configured height has no entry and keys exactly as
/// before.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ColorImageRows {
    /// `(address, width, rows)`, least recently raised first; the first
    /// `len` are live.
    entries: [(u32, u32, u32); Self::CAPACITY],
    len: usize,
}

impl fn64_runtime::state_codec::StateCodec for ColorImageRows {
    fn encode(&self, out: &mut Vec<u8>) {
        self.live().to_vec().encode(out);
    }
    fn decode(
        input: &mut fn64_runtime::state_codec::StateReader<'_>,
    ) -> Result<Self, fn64_runtime::state_codec::StateDecodeError> {
        let live = Vec::<(u32, u32, u32)>::decode(input)?;
        if live.len() > Self::CAPACITY {
            return Err(fn64_runtime::state_codec::StateDecodeError::InvalidValue {
                what: "tall color image count",
                value: live.len() as u64,
            });
        }
        let mut rows = Self::default();
        rows.entries[..live.len()].copy_from_slice(&live);
        rows.len = live.len();
        Ok(rows)
    }
    fn shape(out: &mut String) {
        Vec::<(u32, u32, u32)>::shape(out);
    }
}

impl ColorImageRows {
    /// Distinct tall images remembered; the least recently raised drops
    /// first. Retail games bind a handful of framebuffers.
    const CAPACITY: usize = 8;

    fn live(&self) -> &[(u32, u32, u32)] {
        &self.entries[..self.len]
    }

    /// The rows `image` keys when the host configures `configured_height`.
    /// A configured height of zero stays zero.
    pub(crate) fn rows(&self, image: ColorImage, configured_height: u32) -> u32 {
        if configured_height == 0 {
            return 0;
        }
        let remembered = self
            .live()
            .iter()
            .find(|(address, width, _)| *address == image.address().get() && *width == image.width())
            .map_or(0, |(_, _, rows)| *rows);
        remembered.max(configured_height)
    }

    /// Records that a draw into the image at `address`, `width` pixels wide,
    /// was scissored to `rows`.
    pub(crate) fn raise(&mut self, address: u32, width: u32, rows: u32) {
        let mut live: Vec<(u32, u32, u32)> = self.live().to_vec();
        let rows = match live.iter().position(|(a, w, _)| *a == address && *w == width) {
            Some(index) => live.remove(index).2.max(rows),
            None => rows,
        };
        live.push((address, width, rows));
        if live.len() > Self::CAPACITY {
            live.remove(0);
        }
        self.len = live.len();
        self.entries[..self.len].copy_from_slice(&live);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ColorTargetKey {
    address: PhysicalAddress,
    extent: ColorTargetExtent,
    format: ColorTargetFormat,
    range: PhysicalRange,
}

impl ColorTargetKey {
    pub fn try_new(
        address: PhysicalAddress,
        extent: ColorTargetExtent,
        format: ColorTargetFormat,
    ) -> Result<Self, TargetError> {
        let byte_len = extent
            .pixels()
            .checked_mul(format.bytes_per_pixel())
            .ok_or(TargetError::TargetByteLengthOverflow { extent, format })?;
        let end =
            address
                .get()
                .checked_add(byte_len)
                .ok_or(TargetError::TargetAddressOverflow {
                    start: address.get(),
                    byte_len,
                })?;
        let range = address.layout().range(address.get(), end)?;
        Ok(Self {
            address,
            extent,
            format,
            range,
        })
    }

    /// A register can be detached or inherited from a different capture.
    /// Only the packet's installed memory limits resident rows.
    pub(crate) fn bind_packet_image(
        image: ColorImage,
        rows: u32,
        layout: PhysicalMemoryLayout,
    ) -> Result<Self, TargetError> {
        let address = layout.address(image.address().get())?;
        let format = ColorTargetFormat::try_from_rdp(image.format(), image.size())?;
        let extent = ColorTargetExtent::try_new(image.width(), rows)?;
        let stride = image.width().checked_mul(format.bytes_per_pixel())
            .ok_or(TargetError::TargetByteLengthOverflow { extent, format })?;
        let bpp = format.bytes_per_pixel();
        let available = (layout.bytes() - address.get()) / bpp * bpp;
        if available == 0 {
            return Err(TargetError::NoRowInInstalledRdram {
                start: address.get(),
                row_bytes: stride,
            });
        }
        if rows <= available / stride {
            return Self::try_new(address, extent, format);
        }
        // N64brew, RDRAM Interface, "Accesses outside of mapped RDRAM chips".
        // The CPU raster needs a rectangular workspace. Its last row can be
        // padded, but the journal, hidden bits and depth aliases stop at range.
        let extent = ColorTargetExtent::try_new(image.width(), available.div_ceil(stride))?;
        let range = layout.range(address.get(), address.get() + available)?;
        Ok(Self { address, extent, format, range })
    }

    pub(crate) fn raster_bytes(self) -> usize {
        self.extent.pixels() as usize * self.format.bytes_per_pixel() as usize
    }

    pub(crate) fn has_partial_row(self) -> bool {
        self.raster_bytes() != self.range.len() as usize
    }

    pub(crate) fn resident_pixels(self) -> u32 {
        self.range.len() / self.format.bytes_per_pixel()
    }

    pub(crate) fn resident_extent(self) -> ColorTargetExtent {
        self.extent.linear_prefix(self.resident_pixels())
    }

    /// Geometry replay and HLE require complete rows. Raw DPC packets
    /// use `bind_packet_image` to retain the final partial row as well.
    pub(crate) fn bind_color_image(
        image: ColorImage,
        configured_height: u32,
    ) -> Result<Self, TargetError> {
        let format = ColorTargetFormat::try_from_rdp(image.format(), image.size())?;
        let configured = ColorTargetExtent::try_new(image.width(), configured_height)?;
        let address = image.address();
        let row_bytes = image
            .width()
            .checked_mul(format.bytes_per_pixel())
            .ok_or(TargetError::TargetByteLengthOverflow {
                extent: configured,
                format,
            })?;
        let resident_rows = (address.layout().bytes() - address.get()) / row_bytes;
        if resident_rows == 0 {
            return Err(TargetError::NoRowInInstalledRdram {
                start: address.get(),
                row_bytes,
            });
        }
        Self::try_new(
            address,
            ColorTargetExtent::try_new(image.width(), configured_height.min(resident_rows))?,
            format,
        )
    }

    pub const fn address(self) -> PhysicalAddress {
        self.address
    }

    pub const fn extent(self) -> ColorTargetExtent {
        self.extent
    }

    pub const fn format(self) -> ColorTargetFormat {
        self.format
    }

    pub const fn range(self) -> PhysicalRange {
        self.range
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetRectangle {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl TargetRectangle {
    pub fn try_new(x: u32, y: u32, width: u32, height: u32) -> Result<Self, TargetError> {
        if width == 0 || height == 0 {
            return Err(TargetError::ZeroRectangle {
                x,
                y,
                width,
                height,
            });
        }
        x.checked_add(width)
            .ok_or(TargetError::RectangleCoordinateOverflow {
                axis: "x",
                origin: x,
                length: width,
            })?;
        y.checked_add(height)
            .ok_or(TargetError::RectangleCoordinateOverflow {
                axis: "y",
                origin: y,
                length: height,
            })?;
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }

    pub const fn x(self) -> u32 {
        self.x
    }

    pub const fn y(self) -> u32 {
        self.y
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn is_full(self, extent: ColorTargetExtent) -> bool {
        self.x == 0 && self.y == 0 && self.width == extent.width && self.height == extent.height
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetGeneration(u64);

impl TargetGeneration {
    pub const FIRST: Self = Self(1);

    pub const fn get(self) -> u64 {
        self.0
    }

    fn successor(self, key: ColorTargetKey) -> Result<Self, TargetError> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(TargetError::GenerationExhausted { key, current: self })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetRowRange {
    row: u32,
    first_pixel: u32,
    pixel_count: u32,
    bytes: PhysicalRange,
}

impl TargetRowRange {
    pub const fn row(self) -> u32 {
        self.row
    }

    pub const fn first_pixel(self) -> u32 {
        self.first_pixel
    }

    pub const fn pixel_count(self) -> u32 {
        self.pixel_count
    }

    pub const fn bytes(self) -> PhysicalRange {
        self.bytes
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ExactRowPlan {
    key: ColorTargetKey,
    generation: TargetGeneration,
    rectangle: TargetRectangle,
}

impl ExactRowPlan {
    pub const fn key(&self) -> ColorTargetKey {
        self.key
    }

    pub const fn generation(&self) -> TargetGeneration {
        self.generation
    }

    pub const fn rectangle(&self) -> TargetRectangle {
        self.rectangle
    }

    pub fn rows(&self) -> TargetRows {
        TargetRows {
            key: self.key,
            rectangle: self.rectangle,
            next_row: 0,
        }
    }
}

pub struct TargetRows {
    key: ColorTargetKey,
    rectangle: TargetRectangle,
    next_row: u32,
}

impl Iterator for TargetRows {
    type Item = TargetRowRange;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_row == self.rectangle.height {
            return None;
        }
        let row = self.rectangle.y + self.next_row;
        self.next_row += 1;
        let bpp = self.key.format.bytes_per_pixel();
        let first_pixel = row * self.key.extent.width + self.rectangle.x;
        let start = self.key.address.get() + first_pixel * bpp;
        if start >= self.key.range.end() {
            return None;
        }
        let end = (start + self.rectangle.width * bpp).min(self.key.range.end());
        let bytes = self
            .key
            .address
            .layout()
            .range(start, end)
            .expect("validated target and rectangle make every planned row in-bounds");
        Some(TargetRowRange {
            row,
            first_pixel,
            pixel_count: (end - start) / bpp,
            bytes,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let end = self.rectangle.y + self.rectangle.height;
        let cut = end == self.key.extent.height
            && ((end - 1) * self.key.extent.width + self.rectangle.x)
                >= self.key.resident_pixels();
        let remaining = (self.rectangle.height - u32::from(cut)).saturating_sub(self.next_row) as usize;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for TargetRows {}

#[derive(Debug, PartialEq, Eq)]
pub struct CandidateColorTarget {
    key: ColorTargetKey,
    generation: TargetGeneration,
    predecessor: Option<TargetGeneration>,
}

impl CandidateColorTarget {
    pub const fn key(&self) -> ColorTargetKey {
        self.key
    }

    pub const fn generation(&self) -> TargetGeneration {
        self.generation
    }

    pub const fn predecessor(&self) -> Option<TargetGeneration> {
        self.predecessor
    }

    /// Seals a sparse checkpoint directly from a horizontal row-band strip
    /// `[strip_y0..strip_y1)` executed against a host-materialized predecessor
    /// resident, avoiding cloning untouched rows outside the drawn strip.
    pub(crate) fn admit_sparse_strip_checkpoint(
        self,
        claimed: TargetRectangle,
        strip_y0: u32,
        strip_bytes: &[u8],
        strip_coverage: &[u8],
        accesses: &[ResourceAccess],
    ) -> Result<(SparseInitializedColorCheckpoint, Vec<CompletedWrite>), TargetError> {
        let key = self.key;
        let extent = key.extent;
        if claimed.x + claimed.width > extent.width || claimed.y + claimed.height > extent.height {
            return Err(TargetError::RectangleOutOfBounds {
                key,
                rectangle: claimed,
            });
        }
        assert!(
            self.predecessor.is_some(),
            "sparse strip checkpoint requires a durable host-materialized predecessor"
        );
        let bpp = key.format.bytes_per_pixel() as usize;
        let row_pixels = extent.width as usize;
        let row_bytes = row_pixels * bpp;
        assert_eq!(strip_bytes.len() % row_bytes, 0);
        let strip_rows = strip_bytes.len() / row_bytes;
        assert_eq!(strip_coverage.len(), strip_rows * row_pixels);

        let base = key.address.get();
        let target_end = key.range.end();
        let strip_byte_start = (strip_y0 as usize) * row_bytes;
        let strip_byte_end = strip_byte_start + strip_bytes.len();
        let strip_pixel_start = (strip_y0 as usize) * row_pixels;

        let mut patches = Vec::with_capacity(accesses.len());
        let mut cell_count = 0usize;
        for &access in accesses {
            let ResourceRegion::Rdram { range, .. } = access.region() else {
                return Err(TargetError::SparseCheckpointNonRdramWrite {
                    operation: access.operation().get(),
                });
            };
            if range.start().get() < base || range.end() > target_end {
                return Err(TargetError::SparseCheckpointRangeOutsideTarget { key, range });
            }
            let start = (range.start().get() - base) as usize;
            let len = range.len() as usize;
            let end = start + len;
            if start < strip_byte_start || end > strip_byte_end {
                return Err(TargetError::SparseCheckpointRangeOutsideTarget { key, range });
            }
            let local_start = start - strip_byte_start;
            let bytes: Arc<[u8]> = strip_bytes[local_start..local_start + len].into();
            let write =
                CompletedWrite::try_from_bytes(access, &bytes).map_err(TargetError::Address)?;
            cell_count += len / bpp;
            patches.push(SparseColorPatch { write, bytes });
        }

        let mut coverage = Vec::with_capacity(cell_count);
        let hidden = HiddenCoveragePublication::try_from_fragments(
            key,
            patches.iter().map(|patch| {
                let start = sparse_byte_offset(patch.write, base);
                let bytes = patch.bytes.as_ref();
                let pix_start = start / bpp - strip_pixel_start;
                let pix_len = bytes.len() / bpp;
                let cells = &strip_coverage[pix_start..pix_start + pix_len];
                coverage.extend_from_slice(cells);
                (start, bytes, cells)
            }),
        )?;

        let writes = patches.iter().map(|patch| patch.write).collect();
        let proof = InitializedRegionProof {
            range: key.range,
            rows: claimed.height,
            covered: claimed,
            generation: self.generation,
        };
        let checkpoint = SparseInitializedColorCheckpoint {
            key,
            generation: self.generation,
            predecessor: self.predecessor,
            proof,
            patches: patches.into_boxed_slice(),
            coverage: coverage.into_boxed_slice(),
            hidden,
            first_generation_base: None,
        };
        Ok((checkpoint, writes))
    }

    pub fn plan_rows(&self, rectangle: TargetRectangle) -> Result<ExactRowPlan, TargetError> {
        let extent = self.key.extent;
        let end_x = rectangle.x + rectangle.width;
        let end_y = rectangle.y + rectangle.height;
        if end_x > extent.width || end_y > extent.height {
            return Err(TargetError::RectangleOutOfBounds {
                key: self.key,
                rectangle,
            });
        }
        Ok(ExactRowPlan {
            key: self.key,
            generation: self.generation,
            rectangle,
        })
    }

    /// Validates a move-only completion capability issued by the future raster
    /// owner. Row planning alone cannot construct `CompletedColorTargetWrite`.
    pub(crate) fn admit_completed_initialization(
        self,
        completed: CompletedColorTargetWrite,
    ) -> Result<InitializedCandidateColorTarget, TargetError> {
        if completed.key != self.key
            || completed.generation != self.generation
            || completed.range != self.key.range
        {
            return Err(TargetError::InitializationPlanMismatch {
                candidate_key: self.key,
                candidate_generation: self.generation,
                plan_key: completed.key,
                plan_generation: completed.generation,
                candidate_range: self.key.range,
                plan_range: completed.range,
            });
        }
        if completed.device_bytes.key != self.key
            || completed.device_bytes.generation != self.generation
            || completed.device_bytes.format != self.key.format
        {
            return Err(TargetError::CompletedByteDomainMismatch {
                key: self.key,
                generation: self.generation,
                byte_key: completed.device_bytes.key,
                byte_generation: completed.device_bytes.generation,
                expected_format: self.key.format,
                actual_format: completed.device_bytes.format,
            });
        }
        let expected_byte_len = self.key.raster_bytes();
        if completed.device_bytes.bytes.len() != expected_byte_len {
            return Err(TargetError::CompletedByteLengthMismatch {
                key: self.key,
                generation: self.generation,
                expected: expected_byte_len,
                actual: completed.device_bytes.bytes.len(),
            });
        }
        // **A partial rectangle is admitted, and the uncovered region is
        // recorded rather than forgotten.**
        //
        // This used to refuse any partial completion of a brand-new target
        // (`PartialNewTargetInitialization`), on the reasoning that its
        // untouched bytes would be fabricated zeros. The premise was right
        // -- `fill::execute_fill_rectangle`'s brand-new arm really does
        // allocate a zero buffer -- but the reaction was wrong, and it was
        // wrong about the hardware: an N64 colour image is just RDRAM, and
        // the bytes outside a fill are whatever was already there. Hardware
        // has no notion of an uninitialized framebuffer to refuse.
        //
        // Refusing also cost real content. A partial-rect fill is ordinary
        // (the differential's `top-left-quadrant`, `single-pixel` and
        // `last-column-last-row` cases are all completed by
        // `fn64-render-reference`, which seeds its target from guest RDRAM
        // at `backend/imp.rs:440-447`), and a scissored fill is partial by
        // construction, so the refusal would have swallowed every clipped
        // rectangle the scissor fix now produces.
        //
        // **What keeps the fabricated zeros from becoming content**, which
        // is the invariant the old guard was really protecting:
        //
        // 1. They are never copied to guest RDRAM. The guest copy-back
        //    slices this buffer strictly by the DECLARED write ranges
        //    (`production.rs`'s `committed_guest_render_target_bytes`,
        //    consumed by `fn64-abi`'s `copy_committed_guest_writes`), and
        //    the decoder declares exactly the rectangle's own rows --
        //    now including the scissor clip, so declared and painted agree.
        //    A pixel this completion did not cover is in no declared range,
        //    so no digest is taken over it and no guest byte is written
        //    from it.
        // 2. They are named here, not assumed away. `covered` carries the
        //    rectangle this generation actually proved, so a later reader
        //    that wants to know which pixels are real can ask instead of
        //    inferring it from a row count.
        //
        // The residual, stated rather than hidden: a LATER packet against
        // the same target seeds its accumulator from this resident's full
        // buffer (`production.rs`'s `stage_and_report`), so an uncovered
        // pixel's zero survives into the next generation's buffer. It still
        // reaches no guest byte unless some later command declares a write
        // over it -- and if one does, that command paints it, because
        // declaration and execution now share one geometry. Closing the
        // gap properly means seeding a brand-new target from guest memory;
        // `docs/rt64/RT64-FILL-PARTIAL-SEED.md` records why that is possible and
        // what it costs.
        Ok(InitializedCandidateColorTarget {
            candidate: self,
            proof: InitializedRegionProof {
                range: completed.range,
                rows: completed.rectangle.height,
                covered: completed.rectangle,
                generation: completed.generation,
            },
            rectangle: completed.rectangle,
            device_bytes: completed.device_bytes,
            coverage: completed.coverage,
            prevalidated_hidden: PrevalidatedHiddenCoverage::Unchecked,
        })
    }
}

/// Opaque evidence that the raster owner completed every named device-byte
/// write. Its only production constructor is private to the M3.3c raster
/// owner and consumes exact GPU-completion authority, and the type itself is
/// not exported at the crate root. A row plan by itself therefore cannot
/// publish a resident.
#[derive(Debug, PartialEq, Eq)]
pub struct CompletedColorTargetWrite {
    key: ColorTargetKey,
    generation: TargetGeneration,
    range: PhysicalRange,
    rectangle: TargetRectangle,
    device_bytes: DeviceColorBytes,
    coverage: ColorCoverageState,
}

impl CompletedColorTargetWrite {
    /// The M4.3.4 fill executor's own production constructor. `device_bytes`
    /// must already be the target's full-extent byte content (enforced by
    /// [`DeviceColorBytes::new_for_fill`]); `rectangle` records the actual
    /// sub-region the executor wrote, for [`InitializedRegionProof`].
    pub(crate) fn new_for_fill(
        key: ColorTargetKey,
        generation: TargetGeneration,
        range: PhysicalRange,
        rectangle: TargetRectangle,
        device_bytes: DeviceColorBytes,
        coverage: Option<ColorCoverageState>,
    ) -> Self {
        let coverage = coverage.unwrap_or_else(|| ColorCoverageState::unknown(key.extent()));
        assert_eq!(coverage.len(), key.extent().pixels() as usize);
        Self {
            key,
            generation,
            range,
            rectangle,
            device_bytes,
            coverage,
        }
    }

    pub const fn rectangle(&self) -> TargetRectangle {
        self.rectangle
    }

    pub const fn device_bytes(&self) -> &DeviceColorBytes {
        &self.device_bytes
    }

    pub(crate) const fn coverage(&self) -> &ColorCoverageState {
        &self.coverage
    }

    /// Transfers the already-validated full-target bytes to the next
    /// scheduled color command. An intermediate completion has no authority
    /// consumer of its own; only the schedule's final completion is admitted
    /// for publication, so retaining this buffer's sole owner avoids a
    /// duplicate full-target copy without widening construction authority.
    #[cfg(test)]
    pub(crate) fn into_device_color_bytes(self) -> DeviceColorBytes {
        self.device_bytes
    }

    pub(crate) fn into_task_accumulator(self) -> (Vec<u8>, ColorCoverageState) {
        (self.device_bytes.into_vec(), self.coverage)
    }

    /// Widens this completion's claimed rectangle to `rectangle`, leaving
    /// every byte untouched.
    ///
    /// The N-command accumulation seam's own need: with several fills and
    /// texrects composing into one buffer, the *last* command's completion
    /// carries the composed bytes but claims only its own sub-rectangle,
    /// while the region the composed buffer actually proves is the union of
    /// every command's. `admit_completed_initialization` reads exactly this
    /// rectangle to decide whether a brand-new target is fully initialized,
    /// so reporting the last command's alone would understate what N proved
    /// and reject a legitimately complete composition.
    ///
    /// Deliberately takes the rectangle rather than computing a union here:
    /// the caller is the only party that saw every command, and a union
    /// recomputed from one completion would have nothing to union with.
    ///
    /// Nonclaim: this asserts nothing about the bytes, and cannot -- the
    /// caller vouches that every pixel in `rectangle` came from a proven
    /// write, exactly as it vouches for the single-command case.
    pub(crate) fn with_claimed_rectangle(self, rectangle: TargetRectangle) -> Self {
        Self { rectangle, ..self }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitializedRegionProof {
    range: PhysicalRange,
    rows: u32,
    /// The exact rectangle this generation proved, which is NOT always the
    /// whole target: a partial fill is admitted (see
    /// `admit_completed_initialization`), and the pixels outside this
    /// rectangle were never written by the command that produced this
    /// generation.
    ///
    /// Retained because `rows` cannot answer the question a reader actually
    /// has. It is a height with no origin, so it can say "two rows are
    /// real" but never *which* two -- and nothing in the crate reads it to
    /// make a decision. This field is what a reader should consult.
    covered: TargetRectangle,
    generation: TargetGeneration,
}

impl InitializedRegionProof {
    pub const fn range(self) -> PhysicalRange {
        self.range
    }

    pub const fn rows(self) -> u32 {
        self.rows
    }

    /// The rectangle this generation actually wrote. Pixels outside it were
    /// not covered by the completion that published this resident.
    pub const fn covered(self) -> TargetRectangle {
        self.covered
    }

    /// Whether this generation's completion covered the whole target.
    pub const fn is_full(self, extent: ColorTargetExtent) -> bool {
        self.covered.is_full(extent)
    }

    pub const fn generation(self) -> TargetGeneration {
        self.generation
    }
}

/// Hidden-coverage validation and written-span coalescing performed off the
/// emulation-thread join timer (on the `fn64-rdp` worker) once an
/// [`InitializedCandidateColorTarget`]'s bytes and coverage are immutable.
#[derive(Debug, PartialEq, Eq)]
enum PrevalidatedHiddenCoverage {
    Unchecked,
    FullValidated,
    WrittenRangesValidated(Vec<(usize, usize)>),
}

#[derive(Debug, PartialEq, Eq)]
pub struct InitializedCandidateColorTarget {
    candidate: CandidateColorTarget,
    proof: InitializedRegionProof,
    /// The exact rectangle the admitted completion claimed.
    ///
    /// Retained alongside `proof`, which keeps only the row count:
    /// composing a second write onto this generation's bytes needs to know
    /// *where* the proven region is, not just how tall it is.
    /// `InitializedRegionProof` is a published shape this file does not
    /// widen for one caller.
    rectangle: TargetRectangle,
    device_bytes: DeviceColorBytes,
    coverage: ColorCoverageState,
    prevalidated_hidden: PrevalidatedHiddenCoverage,
}

/// A prevalidated, move-only resident publication which exclusively borrows
/// the registry until it is either dropped or published.
///
/// The raster owner prepares this capability before transferring the guest
/// commit ticket. That makes target publication after a successful guest
/// commit structurally infallible: no competing candidate can change the
/// predecessor, the overlapping residents it supersedes, or capacity while
/// this capability exists.
pub(crate) struct ResidentPublication<'registry> {
    registry: &'registry mut ColorTargetRegistry,
    initialized: InitializedCandidateColorTarget,
    /// `None` publishes the entire resident target into `RdramHiddenCoverage`;
    /// `Some(ranges)` publishes only the coalesced target-relative byte spans
    /// written by this successor generation (all untouched pixels were already
    /// published by the resident predecessor).
    hidden_ranges: Option<Vec<(usize, usize)>>,
}

impl<'registry> ResidentPublication<'registry> {
    pub(crate) fn publish(self, writes: Option<&[CompletedWrite]>) -> &'registry ResidentColorTarget {
        let key = self.initialized.candidate.key;
        let rect = self.initialized.rectangle;
        match self.hidden_ranges.as_deref() {
            Some([]) => {}
            Some(ranges) => {
                Arc::make_mut(&mut self.registry.hidden_coverage).apply_validated_ranges(
                    key,
                    self.initialized.device_bytes.device_bytes(),
                    &self.initialized.coverage,
                    ranges,
                );
            }
            None => {
                Arc::make_mut(&mut self.registry.hidden_coverage).apply_validated_full(
                    key,
                    self.initialized.device_bytes.device_bytes(),
                    &self.initialized.coverage,
                );
            }
        }
        let next = ResidentColorTarget {
            key,
            generation: self.initialized.candidate.generation,
            initialized: self.initialized.proof,
            storage: ResidentColorStorage::HostMaterialized {
                device_bytes: self.initialized.device_bytes,
                coverage: self.initialized.coverage,
            },
            rdram: ResidentRdram::Committed,
            hidden_fully_published: true,
        };
        let index = self.registry.install_resident_index(next);
        if !self.registry.depth_buffers.surfaces.is_empty() {
            if let Some(device_bytes) = self.registry.residents[index].try_device_bytes() {
                let bytes = device_bytes.device_bytes();
                let depths = Arc::make_mut(&mut self.registry.depth_buffers);
                match writes {
                    Some(writes) => depths.sync_on_color_ranges(key, bytes, writes.iter().map(color_range)),
                    None => depths.sync_on_color_write_rect(key, bytes, rect),
                }
            }
        }
        &self.registry.residents[index]
    }
}

/// Move-only staged GPU-resident color-target publication produced under
/// [`crate::DpcReadbackMode::DeferredGpuResident`] with 0 `device.poll(Wait)`
/// stalls. Redeemed in `publish_raw_dpc` via
/// [`ColorTargetRegistry::prepare_deferred_gpu_publication`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DeferredGpuTargetPublication {
    pub(crate) candidate: CandidateColorTarget,
    pub(crate) rectangle: TargetRectangle,
    pub(crate) surface_generation: crate::targets::rdp_raster::SurfaceGeneration,
}

impl DeferredGpuTargetPublication {
    pub(crate) const fn key(&self) -> ColorTargetKey {
        self.candidate.key
    }

    pub(crate) const fn generation(&self) -> TargetGeneration {
        self.candidate.generation
    }
}

/// Prevalidated, move-only publication token installing a GPU-resident
/// deferred target without host-byte materialization.
pub(crate) struct DeferredGpuResidentPublication<'registry> {
    registry: &'registry mut ColorTargetRegistry,
    deferred: DeferredGpuTargetPublication,
}

impl<'registry> DeferredGpuResidentPublication<'registry> {
    pub(crate) fn publish(self, writes: &[CompletedWrite]) -> &'registry ResidentColorTarget {
        let key = self.deferred.candidate.key;
        let generation = self.deferred.candidate.generation;
        let rect = self.deferred.rectangle;
        let next = ResidentColorTarget {
            key,
            generation,
            initialized: InitializedRegionProof {
                range: key.range(),
                rows: rect.height(),
                covered: rect,
                generation,
            },
            storage: ResidentColorStorage::GpuResidentDeferred {
                surface_generation: self.deferred.surface_generation,
            },
            rdram: ResidentRdram::AheadOfRdram,
            hidden_fully_published: false,
        };
        let index = self.registry.install_resident_index(next);
        self.registry.supersede_depth_with_deferred_color(key, writes);
        &self.registry.residents[index]
    }
}

impl InitializedCandidateColorTarget {
    pub const fn key(&self) -> ColorTargetKey {
        self.candidate.key
    }

    pub const fn generation(&self) -> TargetGeneration {
        self.candidate.generation
    }

    pub const fn initialized_region(&self) -> InitializedRegionProof {
        self.proof
    }

    /// The rectangle the admitted completion claimed -- what this
    /// generation's bytes are proven to cover.
    pub const fn initialized_rectangle(&self) -> TargetRectangle {
        self.rectangle
    }

    pub const fn device_bytes(&self) -> &DeviceColorBytes {
        &self.device_bytes
    }

    pub(crate) const fn coverage(&self) -> &ColorCoverageState {
        &self.coverage
    }

    /// Prevalidates hidden coverage and (for successor candidates) coalesces
    /// `writes` into disjoint target-relative byte spans on the worker thread
    /// so `publish_raw_dpc` performs zero sorting or re-validation inside the
    /// emulation-thread join timer.
    pub(crate) fn prevalidate_hidden_for_writes(
        &mut self,
        writes: &[CompletedWrite],
    ) -> Result<(), TargetError> {
        let key = self.candidate.key;
        if self.candidate.predecessor.is_some() {
            let ranges = coalesce_target_write_ranges(key, writes)?;
            RdramHiddenCoverage::validate_ranges(
                key,
                self.device_bytes.device_bytes(),
                &self.coverage,
                &ranges,
            )?;
            self.prevalidated_hidden = PrevalidatedHiddenCoverage::WrittenRangesValidated(ranges);
        } else {
            RdramHiddenCoverage::validate_full(
                key,
                self.device_bytes.device_bytes(),
                &self.coverage,
            )?;
            self.prevalidated_hidden = PrevalidatedHiddenCoverage::FullValidated;
        }
        Ok(())
    }

    /// Captures exactly the journal-declared byte payloads of this completed
    /// generation while leaving its one full-target image available to the
    /// ordered task accumulator. The sparse value is independently move-only:
    /// publication can advance this generation without retaining a second
    /// full framebuffer image.
    pub(crate) fn sparse_checkpoint(
        &self,
        writes: &[CompletedWrite],
    ) -> Result<SparseInitializedColorCheckpoint, TargetError> {
        self.capture_sparse_checkpoint(writes.iter().map(|write| (write.access(), Some(*write))))
    }

    /// Materializes one journal's exact payloads, write commitments, visible
    /// coverage, and hidden-coverage publication from the final accumulator.
    /// The returned checkpoint and writes share the same derived
    /// facts; no caller needs to hash the full-target slices before copying
    /// and hashing those slices again for sparse publication.
    pub(crate) fn sparse_checkpoint_from_accesses(
        &self,
        accesses: &[ResourceAccess],
    ) -> Result<(SparseInitializedColorCheckpoint, Vec<CompletedWrite>), TargetError> {
        let checkpoint =
            self.capture_sparse_checkpoint(accesses.iter().map(|access| (*access, None)))?;
        let writes = checkpoint.patches.iter().map(|patch| patch.write).collect();
        Ok((checkpoint, writes))
    }

    fn capture_sparse_checkpoint(
        &self,
        accesses: impl ExactSizeIterator<Item = (ResourceAccess, Option<CompletedWrite>)>,
    ) -> Result<SparseInitializedColorCheckpoint, TargetError> {
        let key = self.key();
        let base = key.address().get();
        let target_end = key.range().end();
        let mut patches = Vec::with_capacity(accesses.len());
        let mut cell_count = 0;
        for (access, expected) in accesses {
            let ResourceRegion::Rdram { range, .. } = access.region() else {
                return Err(TargetError::SparseCheckpointNonRdramWrite {
                    operation: access.operation().get(),
                });
            };
            if range.start().get() < base || range.end() > target_end {
                return Err(TargetError::SparseCheckpointRangeOutsideTarget { key, range });
            }
            let start = (range.start().get() - base) as usize;
            let end = start + range.len() as usize;
            let bytes: Arc<[u8]> = self.device_bytes.device_bytes()[start..end].into();
            let cells = self.coverage.cells_for_byte_range(key, start, bytes.len());
            let write =
                CompletedWrite::try_from_bytes(access, &bytes).map_err(TargetError::Address)?;
            if expected.is_some_and(|expected| write != expected) {
                return Err(TargetError::SparseCheckpointDigestMismatch {
                    operation: access.operation().get(),
                });
            }
            cell_count += cells.len();
            patches.push(SparseColorPatch { write, bytes });
        }
        let mut coverage = Vec::with_capacity(cell_count);
        let hidden = HiddenCoveragePublication::try_from_fragments(
            key,
            patches.iter().map(|patch| {
                let start = sparse_byte_offset(patch.write, base);
                let bytes = patch.bytes.as_ref();
                let cells = self.coverage.cells_for_byte_range(key, start, bytes.len());
                coverage.extend_from_slice(cells);
                (start, bytes, cells)
            }),
        )?;
        Ok(SparseInitializedColorCheckpoint {
            key,
            generation: self.generation(),
            predecessor: self.candidate.predecessor,
            proof: self.proof,
            patches: patches.into_boxed_slice(),
            coverage: coverage.into_boxed_slice(),
            hidden,
            first_generation_base: self.candidate.predecessor.is_none().then(|| {
                (
                    self.device_bytes.clone_shared_bytes(),
                    self.coverage.clone(),
                )
            }),
        })
    }

    pub(crate) fn into_task_accumulator(self) -> (Vec<u8>, ColorCoverageState) {
        (self.device_bytes.into_vec(), self.coverage)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SparseColorPatch {
    write: CompletedWrite,
    bytes: Arc<[u8]>,
}

fn color_range(write: &CompletedWrite) -> PhysicalRange {
    let ResourceRegion::Rdram { range, .. } = write.access().region() else {
        unreachable!("completed colour writes target RDRAM")
    };
    range
}

fn sparse_byte_offset(write: CompletedWrite, base: u32) -> usize {
    (color_range(&write).start().get() - base) as usize
}

/// Coalesces journal-declared RDRAM write ranges for `key` into sorted,
/// disjoint, non-empty target-relative byte spans `(start, end)`.
///
/// Adjacent and overlapping writes (such as contiguous rectangle rows or
/// overlapping triangle scanlines) merge on the fly when already ordered,
/// avoiding redundant validation and page writes in `RdramHiddenCoverage`.
fn coalesce_target_write_ranges(
    key: ColorTargetKey,
    writes: &[CompletedWrite],
) -> Result<Vec<(usize, usize)>, TargetError> {
    if writes.is_empty() {
        return Ok(Vec::new());
    }
    let base = key.address().get();
    let target_end = key.range().end();
    let bpp = key.format().bytes_per_pixel() as usize;
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(writes.len().min(64));
    let mut sorted = true;
    for write in writes {
        let ResourceRegion::Rdram { range, .. } = write.access().region() else {
            return Err(TargetError::HiddenCoverageFragmentOutsideTarget {
                key,
                start: 0,
                len: 0,
            });
        };
        if range.start().get() < base || range.end() > target_end {
            return Err(TargetError::HiddenCoverageFragmentOutsideTarget {
                key,
                start: range.start().get().saturating_sub(base) as usize,
                len: range.len() as usize,
            });
        }
        let start = (range.start().get() - base) as usize;
        let len = range.len() as usize;
        if len == 0 {
            continue;
        }
        if !start.is_multiple_of(bpp) || !len.is_multiple_of(bpp) {
            return Err(TargetError::HiddenCoverageFragmentOutsideTarget { key, start, len });
        }
        let end = start + len;
        if let Some(last) = ranges.last_mut() {
            if start >= last.0 {
                if start <= last.1 {
                    if end > last.1 {
                        last.1 = end;
                    }
                    continue;
                }
            } else {
                sorted = false;
            }
        }
        ranges.push((start, end));
    }
    if !sorted && ranges.len() > 1 {
        ranges.sort_unstable_by_key(|&(start, _)| start);
        let mut write_idx = 0;
        for read_idx in 1..ranges.len() {
            let (start, end) = ranges[read_idx];
            if start <= ranges[write_idx].1 {
                if end > ranges[write_idx].1 {
                    ranges[write_idx].1 = end;
                }
            } else {
                write_idx += 1;
                ranges[write_idx] = (start, end);
            }
        }
        ranges.truncate(write_idx + 1);
    }
    Ok(ranges)
}

/// Journal-bound publication authority for one task-private color
/// generation. It owns only the byte runs the packet declared, never the
/// full target image used to execute the next packet.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SparseInitializedColorCheckpoint {
    key: ColorTargetKey,
    generation: TargetGeneration,
    predecessor: Option<TargetGeneration>,
    proof: InitializedRegionProof,
    patches: Box<[SparseColorPatch]>,
    coverage: Box<[u8]>,
    hidden: HiddenCoveragePublication,
    /// The complete executed image of a generation with no resident
    /// predecessor. Without it the registry would have to invent every byte
    /// outside the patches.
    first_generation_base: Option<(Arc<Vec<u8>>, ColorCoverageState)>,
}

impl SparseInitializedColorCheckpoint {
    pub(crate) const fn key(&self) -> ColorTargetKey {
        self.key
    }

    /// Seals one row-bin member's caller-owned visible and hidden-coverage
    /// patches into journal-bound publication authority. The executor's
    /// vectors are not capabilities: exact cardinality, access identity and
    /// order, byte digests, target containment, coverage, and the claimed
    /// rectangle are all revalidated here before a checkpoint exists.
    // Its one caller (acff_row_bins.rs) was deleted as a disproved
    // experiment (5632b779); kept per 4a99af32's "reusable unwired
    // foundations" retention decision, not as pending work.
    #[cfg(test)]
    pub(crate) fn from_row_bin_execution(
        candidate: &CandidateColorTarget,
        rectangle: TargetRectangle,
        executed: Vec<raw_triangle::PreparedRawTriangleCheckpointPatch>,
        expected: &[ResourceAccess],
    ) -> Result<(Self, Vec<CompletedWrite>), TargetError> {
        if executed.len() != expected.len() {
            return Err(TargetError::SparseCheckpointPatchCountMismatch {
                expected: expected.len(),
                actual: executed.len(),
            });
        }
        if expected.is_empty() {
            return Err(TargetError::SparseCheckpointEmpty);
        }
        let key = candidate.key();
        if rectangle.x() + rectangle.width() > key.extent().width()
            || rectangle.y() + rectangle.height() > key.extent().height()
        {
            return Err(TargetError::RectangleOutOfBounds { key, rectangle });
        }

        let base = key.address().get();
        let target_end = key.range().end();
        let bytes_per_pixel = key.format().bytes_per_pixel();
        let target_width = key.extent().width();
        let mut derived_rectangle: Option<TargetRectangle> = None;
        let mut writes = Vec::with_capacity(expected.len());
        for (position, (executed, expected)) in
            executed.iter().zip(expected.iter().copied()).enumerate()
        {
            if executed.access != expected {
                return Err(TargetError::SparseCheckpointAccessMismatch {
                    position,
                    expected,
                    actual: executed.access,
                });
            }
            let ResourceRegion::Rdram { range, .. } = expected.region() else {
                return Err(TargetError::SparseCheckpointNonRdramWrite {
                    operation: expected.operation().get(),
                });
            };
            if range.start().get() < base || range.end() > target_end {
                return Err(TargetError::SparseCheckpointRangeOutsideTarget { key, range });
            }
            let offset = range.start().get() - base;
            if range.len() == 0
                || offset % bytes_per_pixel != 0
                || range.len() % bytes_per_pixel != 0
            {
                return Err(TargetError::SparseCheckpointAccessNotRow { key, range });
            }
            let first_pixel = offset / bytes_per_pixel;
            let x = first_pixel % target_width;
            let y = first_pixel / target_width;
            let width = range.len() / bytes_per_pixel;
            if x + width > target_width {
                return Err(TargetError::SparseCheckpointAccessNotRow { key, range });
            }
            let row = TargetRectangle::try_new(x, y, width, 1)?;
            derived_rectangle = Some(match derived_rectangle {
                None => row,
                Some(prior) => {
                    let left = prior.x().min(row.x());
                    let top = prior.y().min(row.y());
                    let right = (prior.x() + prior.width()).max(row.x() + row.width());
                    let bottom = (prior.y() + prior.height()).max(row.y() + row.height());
                    TargetRectangle::try_new(left, top, right - left, bottom - top)?
                }
            });
            let write = CompletedWrite::try_from_bytes(expected, &executed.bytes)
                .map_err(TargetError::Address)?;
            writes.push(write);
        }
        let derived_rectangle = derived_rectangle.expect("nonempty expected writes derive a row");
        if rectangle != derived_rectangle {
            return Err(TargetError::SparseCheckpointClaimedRectangleMismatch {
                expected: derived_rectangle,
                actual: rectangle,
            });
        }
        let proof = InitializedRegionProof {
            range: key.range(),
            rows: rectangle.height(),
            covered: rectangle,
            generation: candidate.generation(),
        };
        let mut cell_count = 0;
        let hidden = HiddenCoveragePublication::try_from_fragments(
            key,
            executed.iter().zip(&writes).map(|(row, &write)| {
                cell_count += row.coverage.len();
                (
                    sparse_byte_offset(write, base),
                    row.bytes.as_slice(),
                    row.coverage.as_slice(),
                )
            }),
        )?;
        let mut coverage = Vec::with_capacity(cell_count);
        let patches = executed
            .into_iter()
            .zip(&writes)
            .map(|(row, &write)| {
                coverage.extend_from_slice(&row.coverage);
                SparseColorPatch {
                    write,
                    bytes: row.bytes.into(),
                }
            })
            .collect();
        let checkpoint = Self {
            key,
            generation: candidate.generation(),
            predecessor: candidate.predecessor(),
            proof,
            patches,
            coverage: coverage.into_boxed_slice(),
            hidden,
            first_generation_base: None,
        };
        Ok((checkpoint, writes))
    }

    pub(crate) fn payloads(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.patches.iter().map(|patch| patch.bytes.as_ref())
    }

    pub(crate) fn shared_payloads(&self) -> impl ExactSizeIterator<Item = Arc<[u8]>> + '_ {
        self.patches.iter().map(|patch| Arc::clone(&patch.bytes))
    }

    pub(crate) fn hidden_publication(&self) -> &HiddenCoveragePublication {
        &self.hidden
    }

    #[cfg(test)]
    fn writes(&self) -> impl ExactSizeIterator<Item = CompletedWrite> + '_ {
        self.patches.iter().map(|patch| patch.write)
    }
}

/// Explicit storage residency for one [`ResidentColorTarget`].
///
/// Separates host-materialized color+coverage bytes from GPU-resident targets
/// published under [`crate::DpcReadbackMode::DeferredGpuResident`] so stale or
/// zeroed placeholder host bytes are unrepresentable at the type level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResidentColorStorage {
    HostMaterialized {
        device_bytes: DeviceColorBytes,
        coverage: ColorCoverageState,
    },
    GpuResidentDeferred {
        surface_generation: crate::targets::rdp_raster::SurfaceGeneration,
    },
}

/// Whether guest RDRAM already holds every byte one resident holds.
///
/// Capacity eviction drops only a resident whose bytes RDRAM holds, so the
/// key's next generation can seed from guest memory. A resident published
/// under [`crate::DpcReadbackMode::DeferredGpuResident`] can be the only
/// copy of its bytes until the backend writes them back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResidentRdram {
    Committed,
    AheadOfRdram,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidentColorTarget {
    key: ColorTargetKey,
    generation: TargetGeneration,
    initialized: InitializedRegionProof,
    storage: ResidentColorStorage,
    rdram: ResidentRdram,
    hidden_fully_published: bool,
}

impl ResidentColorTarget {
    pub const fn key(&self) -> ColorTargetKey {
        self.key
    }

    pub const fn generation(&self) -> TargetGeneration {
        self.generation
    }

    pub const fn initialized_region(&self) -> InitializedRegionProof {
        self.initialized
    }

    /// A GPU-resident target is never evictable: the registry holds no host
    /// copy of its bytes to prove RDRAM matches.
    const fn evictable(&self) -> bool {
        matches!(self.rdram, ResidentRdram::Committed)
            && matches!(self.storage, ResidentColorStorage::HostMaterialized { .. })
    }

    /// Returns host-materialized device bytes when available, or `None` if
    /// this resident is still GPU-resident (`DeferredGpuResident`).
    pub const fn try_device_bytes(&self) -> Option<&DeviceColorBytes> {
        match &self.storage {
            ResidentColorStorage::HostMaterialized { device_bytes, .. } => Some(device_bytes),
            ResidentColorStorage::GpuResidentDeferred { .. } => None,
        }
    }

    /// Returns host-materialized coverage state when available, or `None` if
    /// this resident is still GPU-resident (`DeferredGpuResident`).
    pub(crate) const fn try_coverage(&self) -> Option<&ColorCoverageState> {
        match &self.storage {
            ResidentColorStorage::HostMaterialized { coverage, .. } => Some(coverage),
            ResidentColorStorage::GpuResidentDeferred { .. } => None,
        }
    }

    /// Returns the authoritative GPU surface generation when this resident is
    /// still GPU-resident (`DeferredGpuResident`), or `None` if host-materialized.
    pub(crate) const fn deferred_surface_generation(
        &self,
    ) -> Option<crate::targets::rdp_raster::SurfaceGeneration> {
        match &self.storage {
            ResidentColorStorage::HostMaterialized { .. } => None,
            ResidentColorStorage::GpuResidentDeferred {
                surface_generation, ..
            } => Some(*surface_generation),
        }
    }

    #[cfg(test)]
    pub const fn device_bytes(&self) -> &DeviceColorBytes {
        match &self.storage {
            ResidentColorStorage::HostMaterialized { device_bytes, .. } => device_bytes,
            ResidentColorStorage::GpuResidentDeferred { .. } => panic!(
                "ResidentColorTarget::device_bytes called on an unmaterialized GPU-resident target; \
                 materialize via GpuRdpRasterSession first"
            ),
        }
    }

    #[cfg(test)]
    pub(crate) const fn coverage(&self) -> &ColorCoverageState {
        match &self.storage {
            ResidentColorStorage::HostMaterialized { coverage, .. } => coverage,
            ResidentColorStorage::GpuResidentDeferred { .. } => panic!(
                "ResidentColorTarget::coverage called on an unmaterialized GPU-resident target; \
                 materialize via GpuRdpRasterSession first"
            ),
        }
    }

    pub(crate) fn visual_snapshot(
        &self,
        submission: fn64_render_ir::SubmissionIdentity,
    ) -> Result<
        fn64_render::RawDpcVisualTargetSnapshotV1,
        fn64_render::RawDpcVisualTargetSnapshotRefusal,
    > {
        let format = match self.key.format() {
            ColorTargetFormat::Index8 => {
                return Err(fn64_render::RawDpcVisualTargetSnapshotRefusal::Unsupported)
            }
            ColorTargetFormat::Rgba16 => fn64_render::RawDpcVisualTargetFormatV1::Rgba16,
            ColorTargetFormat::Rgba32 => fn64_render::RawDpcVisualTargetFormatV1::Rgba32,
        };
        let (device_bytes, coverage) = match &self.storage {
            ResidentColorStorage::HostMaterialized {
                device_bytes,
                coverage,
            } => (device_bytes, coverage),
            ResidentColorStorage::GpuResidentDeferred { .. } => {
                return Err(fn64_render::RawDpcVisualTargetSnapshotRefusal::Unsupported);
            }
        };
        fn64_render::RawDpcVisualTargetSnapshotV1::try_new(
            submission,
            self.key.address().get(),
            self.key.extent().width(),
            self.key.extent().height(),
            format,
            device_bytes.device_bytes().to_vec(),
            coverage.cells().to_vec(),
        )
    }
}

/// Unpacks one 16-bit big-endian fill halfword into a [`DepthCell`]
/// owned by the colour path, matching `fn64-render-reference/src/depth.rs`'s
/// `EncodedDepth::from_fill_halfword` and `unpack` (Programming Manual Ch. 12.8 Fig. 12.8.2 & Ch. 16).
#[inline(always)]
pub(crate) fn unpack_fill_depth_halfword(visible: u16) -> DepthCell {
    let encoded_z = visible >> 2;
    let hidden = if visible & 1 == 0 { 0u8 } else { 3u8 };
    let encoded_delta = (((visible & 3) as u8) << 2) | hidden;
    DepthCell::image(crate::depth_mode::decode_z(encoded_z), encoded_delta)
}

/// Unpacks an entire 16-bit target byte buffer as depth cells using
/// [`unpack_fill_depth_halfword`].
pub(crate) fn unpack_fill_depth_bytes(bytes: &[u8]) -> Vec<DepthCell> {
    let mut cells = Vec::with_capacity(bytes.len() / 2);
    extend_depth_from_color(&mut cells, bytes);
    cells
}

/// Preserve previously drawn Z and delta-Z when an RGBA16 view exposes more cells.
pub(crate) fn extend_depth_from_color(cells: &mut Vec<DepthCell>, bytes: &[u8]) {
    cells.extend(
        bytes
            .chunks_exact(2)
            .skip(cells.len())
            .map(|chunk| unpack_fill_depth_halfword(u16::from_be_bytes([chunk[0], chunk[1]]))),
    );
}

/// Replaces the cells of a depth image at `address` whose memory a colour write
/// of `bytes` at `start` covers. Depth memory is RDRAM, so the colour image's
/// base, width and format do not matter. A cell half covered keeps its other
/// visible byte.
pub(crate) fn overlay_color_on_depth(
    cells: &mut [DepthCell],
    address: u32,
    start: u32,
    bytes: &[u8],
) {
    let end = start + bytes.len() as u32;
    let span = depth_cell_span(address, cells.len(), start, end);
    if span.is_empty() {
        return;
    }
    let slice = &mut cells[span.clone()];
    let mut idx = 0;
    let mut at = address + span.start as u32 * 2;
    // Peel at most one leading half-covered cell.
    if at < start {
        let cell = &mut slice[0];
        let halfword = [cell.visible_bytes()[0], bytes[0]];
        *cell = unpack_fill_depth_halfword(u16::from_be_bytes(halfword));
        idx = 1;
        at += 2;
    }
    // Tight interior loop over completely covered 2-byte cells.
    let remaining_cells = slice.len() - idx;
    if remaining_cells > 0 {
        let mut full_cells = remaining_cells;
        let last_at = at + (remaining_cells as u32 - 1) * 2;
        let has_trailing_partial = last_at + 2 > end;
        if has_trailing_partial {
            full_cells -= 1;
        }
        if full_cells > 0 {
            let offset = (at - start) as usize;
            let full_bytes = &bytes[offset..offset + full_cells * 2];
            let mut prev_hw = u16::from_be_bytes([full_bytes[0], full_bytes[1]]);
            let mut prev_cell = unpack_fill_depth_halfword(prev_hw);
            let dst = &mut slice[idx..idx + full_cells];
            // Process 4 cells at a time so uniform Z-clear fills skip per-cell
            // decode_z completely while mixed scenes still amortize repeated
            // runs (e.g. sky / background).
            let mut dst_chunks = dst.chunks_exact_mut(4);
            let mut src_chunks = full_bytes.chunks_exact(8);
            for (out4, in8) in (&mut dst_chunks).zip(&mut src_chunks) {
                let hw0 = u16::from_be_bytes([in8[0], in8[1]]);
                let hw1 = u16::from_be_bytes([in8[2], in8[3]]);
                let hw2 = u16::from_be_bytes([in8[4], in8[5]]);
                let hw3 = u16::from_be_bytes([in8[6], in8[7]]);
                if hw0 == prev_hw && hw1 == prev_hw && hw2 == prev_hw && hw3 == prev_hw {
                    out4[0] = prev_cell;
                    out4[1] = prev_cell;
                    out4[2] = prev_cell;
                    out4[3] = prev_cell;
                } else {
                    let mut decode = |hw: u16| -> DepthCell {
                        if hw != prev_hw {
                            prev_hw = hw;
                            prev_cell = unpack_fill_depth_halfword(hw);
                        }
                        prev_cell
                    };
                    out4[0] = decode(hw0);
                    out4[1] = decode(hw1);
                    out4[2] = decode(hw2);
                    out4[3] = decode(hw3);
                }
            }
            for (cell, chunk) in dst_chunks
                .into_remainder()
                .iter_mut()
                .zip(src_chunks.remainder().chunks_exact(2))
            {
                let hw = u16::from_be_bytes([chunk[0], chunk[1]]);
                if hw != prev_hw {
                    prev_hw = hw;
                    prev_cell = unpack_fill_depth_halfword(hw);
                }
                *cell = prev_cell;
            }
        }
        if has_trailing_partial {
            let cell = &mut slice[idx + full_cells];
            let halfword = [bytes[(last_at - start) as usize], cell.visible_bytes()[1]];
            *cell = unpack_fill_depth_halfword(u16::from_be_bytes(halfword));
        }
    }
}

/// The cells of a `len`-cell depth image at `address` that touch `start..end`.
fn depth_cell_span(address: u32, len: usize, start: u32, end: u32) -> std::ops::Range<usize> {
    let last = (end.saturating_sub(address).div_ceil(2) as usize).min(len);
    let first = (start.saturating_sub(address) / 2) as usize;
    first.min(last)..last
}

/// Copies the memory two depth images share from `source` to `target`.
/// Returns `false` when they overlap at odd distance, so no cell of one is a
/// cell of the other.
pub(crate) fn copy_shared_depth(
    (target_address, target): (u32, &mut [DepthCell]),
    (source_address, source): (u32, &[DepthCell]),
) -> bool {
    let end = |address: u32, len: usize| address + len as u32 * 2;
    let start = target_address.max(source_address);
    let end = end(target_address, target.len()).min(end(source_address, source.len()));
    if start >= end {
        return true;
    }
    if (target_address ^ source_address) & 1 != 0 {
        return false;
    }
    let cells = ((end - start) / 2) as usize;
    let to = ((start - target_address) / 2) as usize;
    let from = ((start - source_address) / 2) as usize;
    target[to..to + cells].copy_from_slice(&source[from..from + cells]);
    true
}

/// The contiguous halfwords reachable in installed RDRAM. Rasterization
/// indexes these with the color stride, even when the last row is short.
pub(crate) fn resident_depth_extent(
    z_address: u32,
    color: ColorTargetExtent,
    layout: PhysicalMemoryLayout,
) -> Option<ColorTargetExtent> {
    let pixels = color.pixels().min(layout.bytes().checked_sub(z_address)? / 2);
    (pixels != 0).then(|| color.linear_prefix(pixels))
}

#[derive(Clone, Debug)]
struct DepthSurface {
    extent: ColorTargetExtent,
    cells: Arc<Vec<DepthCell>>,
}

/// Depth images by `SetZImage` address. Several can name the same memory: the
/// extent comes from the host's target height, so images close together overlap
/// even when their draws do not. Cells two surfaces share are always equal. A
/// surface the others cover is dropped, so no memory is held more than twice.
#[derive(Clone, Debug, Default)]
pub(crate) struct RdramDepthBuffers {
    surfaces: std::collections::BTreeMap<u32, DepthSurface>,
}

impl DepthSurface {
    fn end(&self, addr: u32) -> u32 {
        addr.saturating_add(self.extent.pixels().saturating_mul(2))
    }

    // A clear entirely beyond a shorter view still adds a durable tail.
    fn extends_at(&self, addr: u32, key: ColorTargetKey) -> bool {
        key.address.get() == addr
            && key.format == ColorTargetFormat::Rgba16
            && key.resident_pixels() > self.extent.pixels()
    }

    fn cells_for_write(&mut self, extent: ColorTargetExtent, bytes: &[u8]) -> &mut [DepthCell] {
        let cells = Arc::make_mut(&mut self.cells);
        if extent.pixels() > self.extent.pixels() {
            extend_depth_from_color(cells, bytes);
            self.extent = extent;
        }
        cells
    }
}

impl RdramDepthBuffers {
    fn surface_overlaps(z_addr: u32, extent: ColorTargetExtent, range: PhysicalRange) -> bool {
        let len = extent.pixels().saturating_mul(2);
        let z_end = z_addr.saturating_add(len);
        let r_start = range.start().get();
        let r_end = r_start.saturating_add(range.len());
        z_addr < r_end && r_start < z_end
    }

    fn sync_on_color_write_rect(
        &mut self,
        key: ColorTargetKey,
        bytes: &[u8],
        rect: TargetRectangle,
    ) {
        let bpp = key.format.bytes_per_pixel();
        let rows = (rect.y()..rect.y() + rect.height()).filter_map(|row| {
            let start = key.address.get() + (row * key.extent.width() + rect.x()) * bpp;
            let end = (start + rect.width() * bpp).min(key.range.end());
            (start < end).then(|| key.address.layout().range(start, end)
                .expect("a claimed rectangle lies inside its target"))
        });
        self.sync_on_color_ranges(key, bytes, rows);
    }

    /// Marks the cells a deferred colour write replaced. Marking each write as
    /// it publishes keeps every one of them when a later deferred write
    /// supersedes the resident before any readback.
    fn await_deferred_color(
        &mut self,
        key: ColorTargetKey,
        ranges: impl Iterator<Item = PhysicalRange> + Clone,
    ) {
        for (&addr, surface) in &mut self.surfaces {
            if !ranges.clone().any(|range| Self::surface_overlaps(addr, surface.extent, range)) {
                continue;
            }
            debug_assert_eq!((key.address.get() ^ addr) & 1, 0, "the GPU draws whole halfwords");
            let cells = Arc::make_mut(&mut surface.cells);
            for range in ranges.clone() {
                let span = depth_cell_span(addr, cells.len(), range.start().get(), range.end());
                for cell in &mut cells[span] {
                    cell.source = DepthCellSource::AwaitsColor;
                }
            }
        }
    }

    fn resolve_deferred_color(&mut self, key: ColorTargetKey, bytes: &[u8]) {
        let base = key.address.get();
        for (&addr, surface) in &mut self.surfaces {
            if surface.extends_at(addr, key) {
                surface.cells_for_write(key.resident_extent(), &bytes[..key.range.len() as usize]);
            }
            if !Self::surface_overlaps(addr, surface.extent, key.range) {
                continue;
            }
            let cells = Arc::make_mut(&mut surface.cells);
            for index in depth_cell_span(addr, cells.len(), base, key.range.end()) {
                if cells[index].source == DepthCellSource::AwaitsColor {
                    let at = addr + index as u32 * 2;
                    let offset = (at - base) as usize;
                    overlay_color_on_depth(
                        &mut cells[index..=index],
                        at,
                        at,
                        &bytes[offset..offset + 2],
                    );
                }
            }
        }
    }

    // A colour resident can contain stale clear bytes under newer triangle Z.
    // Only the journal's written intervals supersede those depth cells. A
    // bounding box would also replace skipped fields and gaps between draws.
    fn sync_on_color_ranges(
        &mut self,
        key: ColorTargetKey,
        bytes: &[u8],
        ranges: impl Iterator<Item = PhysicalRange> + Clone,
    ) {
        let base = key.address.get();
        for (&addr, surface) in &mut self.surfaces {
            let extends = surface.extends_at(addr, key);
            if !extends
                && !ranges.clone().any(|range| Self::surface_overlaps(addr, surface.extent, range))
            {
                continue;
            }
            let cells = if extends {
                surface.cells_for_write(key.resident_extent(), &bytes[..key.range.len() as usize])
            } else {
                Arc::make_mut(&mut surface.cells)
            };
            for range in ranges.clone() {
                let start = range.start().get();
                let offset = (start - base) as usize;
                let written = &bytes[offset..offset + range.len() as usize];
                overlay_color_on_depth(cells, addr, start, written);
            }
        }
    }

    /// Installs `next` as the newest image at `address` and carries it into
    /// every surface that shares its memory.
    fn publish(&mut self, address: u32, next: DepthSurface) {
        let end = next.end(address);
        let mut shared = Vec::new();
        self.surfaces.retain(|&addr, existing| {
            if addr == address || !(addr < end && address < existing.end(addr)) {
                return true;
            }
            shared.push(addr);
            copy_shared_depth(
                (addr, Arc::make_mut(&mut existing.cells).as_mut_slice()),
                (address, &next.cells),
            )
        });
        self.surfaces.insert(address, next);
        for addr in shared {
            if self.is_covered_by_others(addr) {
                self.surfaces.remove(&addr);
            }
        }
    }

    fn is_covered_by_others(&self, address: u32) -> bool {
        let Some(surface) = self.surfaces.get(&address) else {
            return false;
        };
        let end = surface.end(address);
        let mut covered = address;
        for (&addr, other) in &self.surfaces {
            if addr != address && addr <= covered && (addr ^ address) & 1 == 0 {
                covered = covered.max(other.end(addr));
            }
        }
        covered >= end
    }
}

#[derive(Clone, Debug)]
pub(crate) struct StagedDepthSurface {
    pub(crate) address: u32,
    pub(crate) extent: ColorTargetExtent,
    pub(crate) cells: Arc<Vec<DepthCell>>,
}

/// Durable color-target residency.
///
/// Residents never overlap in RDRAM. Installing a generation for one key
/// supersedes every resident of a different key whose byte range overlaps it:
/// the superseded resident's bytes are stale over the overlap, and the guest
/// copy of every byte it published is already in RDRAM, so the next
/// generation of that key seeds from guest memory instead.
///
/// The hardware has no target registry: any RDRAM address can be a color
/// image, and guest RDRAM is the only framebuffer (paraLLEl-RDP
/// `Renderer::set_color_framebuffer` binds any address, and its submit path
/// marks and locks the bound address's RDRAM pages). Residency here is a
/// cache over RDRAM. A key that needs a slot at or above `capacity`
/// evicts the least recently installed resident
/// that is evictable: its bytes are already in guest RDRAM, and no target
/// the current transaction writes is pinned to it. `residents` is kept in
/// install order, oldest first, and that order is the eviction order. When
/// the transaction holds every resident, the key is installed past
/// `capacity`: those residents are distinct, non-overlapping RDRAM ranges, so
/// installed RDRAM bounds them. Later disjoint installs replace one resident
/// at a time, preserving the larger count. Only a full registry whose unpinned
/// residents are all ahead of RDRAM is refused, by
/// [`TargetError::RegistryFull`] with a [`RegistryFullCause`].
///
/// `retired_watermark` is the highest generation any evicted resident held,
/// whether an overlap superseded it or capacity evicted it. A candidate
/// without a predecessor is minted above it and is accepted only while it
/// stays above it: a predecessor-less candidate planned before an eviction
/// may predate the evicted generation's writes, so its key being absent
/// again does not make it current. One integer bounds this for every key,
/// and a returning key still continues past every generation it had.
#[derive(Clone, Debug)]
pub struct ColorTargetRegistry {
    layout: PhysicalMemoryLayout,
    capacity: NonZeroUsize,
    residents: Vec<ResidentColorTarget>,
    retired_watermark: u64,
    /// Every key the transaction being planned and executed writes. The
    /// decoder planned those writes' guest seed reads against the residency
    /// it saw (`RdpState::known_resident_targets`), so a pinned resident
    /// must survive until its writes install. The next transaction's plan
    /// replaces the set.
    transaction_pins: Vec<ColorTargetKey>,
    hidden_coverage: Arc<RdramHiddenCoverage>,
    depth_buffers: Arc<RdramDepthBuffers>,
}

/// Why a full registry could not evict a resident for a new key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistryFullCause {
    /// The least recently installed unpinned resident holds bytes guest
    /// RDRAM does not have yet, and no committed resident is unpinned.
    ResidentAheadOfRdram { resident: ColorTargetKey },
}

impl core::fmt::Display for RegistryFullCause {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ResidentAheadOfRdram { resident } => {
                write!(f, "unpinned resident {resident:?} is ahead of guest RDRAM")
            }
        }
    }
}

/// The resident set after a sequence of installs, as publication will
/// leave it. Planning replays reservations through it so generations,
/// the watermark, and capacity eviction agree with the installs that
/// redeem them.
struct ResidencyProjection {
    residents: Vec<ProjectedResident>,
    watermark: u64,
}

#[derive(Clone, Copy)]
struct ProjectedResident {
    key: ColorTargetKey,
    generation: TargetGeneration,
    evictable: bool,
}

/// The least recently installed resident that `held` does not name and
/// that is evictable, or `None` when `held` names every resident and the
/// install grows past capacity. `residents` is oldest first.
fn capacity_victim(
    residents: impl IntoIterator<Item = (ColorTargetKey, bool)>,
    held: impl Fn(ColorTargetKey) -> bool,
) -> Result<Option<usize>, RegistryFullCause> {
    let mut ahead_of_rdram = None;
    for (index, (key, evictable)) in residents.into_iter().enumerate() {
        if held(key) {
            continue;
        }
        if evictable {
            return Ok(Some(index));
        }
        ahead_of_rdram.get_or_insert(key);
    }
    ahead_of_rdram.map_or(Ok(None), |resident| {
        Err(RegistryFullCause::ResidentAheadOfRdram { resident })
    })
}

impl ResidencyProjection {
    fn generation_of(&self, key: ColorTargetKey) -> Option<TargetGeneration> {
        self.residents
            .iter()
            .find(|resident| resident.key == key)
            .map(|resident| resident.generation)
    }

    /// Installs `install` as `ColorTargetRegistry::install_resident_index`
    /// will: supersede overlapping residents of other keys, evict the
    /// capacity victim if `install`'s key is new, the set is full and a
    /// victim exists, then make `install` the most recently installed
    /// resident.
    fn install(
        &mut self,
        capacity: NonZeroUsize,
        install: ReservedColorTargetGeneration,
        held: impl Fn(ColorTargetKey) -> bool,
    ) -> Result<(), RegistryFullCause> {
        let watermark = &mut self.watermark;
        self.residents.retain(|resident| {
            if resident.key == install.key || !ranges_overlap(resident.key.range, install.key.range)
            {
                return true;
            }
            *watermark = (*watermark).max(resident.generation.get());
            false
        });
        match self
            .residents
            .iter()
            .position(|resident| resident.key == install.key)
        {
            Some(index) => {
                self.residents.remove(index);
            }
            None if self.residents.len() >= capacity.get() => {
                let victim = capacity_victim(
                    self.residents
                        .iter()
                        .map(|resident| (resident.key, resident.evictable)),
                    |key| key == install.key || held(key),
                )?;
                if let Some(victim) = victim {
                    let evicted = self.residents.remove(victim);
                    self.watermark = self.watermark.max(evicted.generation.get());
                }
            }
            None => {}
        }
        // A reservation's bytes are not committed while it is planned; the
        // transaction pins its key, so evictability only matters after the
        // transaction, when the live registry decides it.
        self.residents.push(ProjectedResident {
            key: install.key,
            generation: install.generation,
            evictable: false,
        });
        Ok(())
    }
}

/// Private generation planner for one ordered renderer transaction.
///
/// Reserving a candidate does not initialize bytes and does not mutate the
/// durable registry. It only establishes the predecessor chain that later
/// completed GPU checkpoints must redeem in the same order. This is the
/// color-target counterpart of `RawDpcExecutionBatch`: later task members
/// can be planned before an earlier member's device result has been read
/// back, without publishing a placeholder resident.
#[derive(Clone)]
pub(crate) struct ColorTargetExecutionBatch {
    reserved: Vec<ReservedColorTargetGeneration>,
}

#[derive(Clone, Copy)]
struct ReservedColorTargetGeneration {
    key: ColorTargetKey,
    generation: TargetGeneration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskColorInput {
    DurableRegistry,
    PriorTaskCheckpoint,
    /// An earlier reservation in this transaction wrote `by`, which overlaps
    /// the candidate. Neither the durable resident (if any) nor a task
    /// checkpoint holds current bytes; the candidate seeds from guest memory
    /// plus the transaction's earlier writes.
    SupersededInTask { by: ColorTargetKey },
}

/// Non-empty proof that a task's completed color checkpoints form one exact
/// generation chain. The proof retains only the chain head's predecessor and
/// the final checkpoint: intermediate framebuffer bytes have no remaining
/// consumer once their successor has completed.
pub(crate) struct CompletedTaskColorSegment<'a> {
    key: ColorTargetKey,
    first_predecessor: Option<TargetGeneration>,
    final_checkpoint: &'a InitializedCandidateColorTarget,
}

/// Move-only final image for a task-private CPU segment. Unlike the borrowed
/// compute-segment proof, this transfers the accumulator into the private
/// registry at a hard execution boundary without cloning it.
pub(crate) struct OwnedTaskColorSegment {
    first_predecessor: Option<TargetGeneration>,
    final_checkpoint: InitializedCandidateColorTarget,
    written_ranges: Vec<PhysicalRange>,
}

/// Infallible install authority for one already-validated task shadow.
/// Construction closes stale-generation, capacity, and payload ownership
/// failures before an enclosing transaction redeems any external
/// coordinator or guest-publication authority. Installation supersedes
/// overlapping residents of other keys.
pub(crate) struct PreparedOwnedTaskShadowInstall {
    expected_resident: Option<TargetGeneration>,
    expected_len: usize,
    expected_watermark: u64,
    written_ranges: Vec<PhysicalRange>,
    next: ResidentColorTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OrderedCpuCandidateReservation {
    key: ColorTargetKey,
    generation: TargetGeneration,
    predecessor: Option<TargetGeneration>,
}

impl OrderedCpuCandidateReservation {
    pub(crate) fn new(candidate: &CandidateColorTarget) -> Self {
        Self {
            key: candidate.key,
            generation: candidate.generation,
            predecessor: candidate.predecessor,
        }
    }

    pub(crate) fn validate(
        self,
        initialized: &InitializedCandidateColorTarget,
    ) -> Result<(), TargetError> {
        if initialized.candidate.key != self.key
            || initialized.candidate.generation != self.generation
            || initialized.candidate.predecessor != self.predecessor
        {
            return Err(TargetError::OrderedCpuCandidateMismatch {
                expected_key: self.key,
                actual_key: initialized.candidate.key,
                expected_generation: self.generation,
                actual_generation: initialized.candidate.generation,
                expected_predecessor: self.predecessor,
                actual_predecessor: initialized.candidate.predecessor,
            });
        }
        Ok(())
    }
}

pub(crate) struct OrderedCpuColorContinuity {
    key: ColorTargetKey,
    first_predecessor: Option<TargetGeneration>,
    tail_generation: TargetGeneration,
    tail_predecessor: Option<TargetGeneration>,
    written_ranges: Vec<PhysicalRange>,
}

impl OrderedCpuColorContinuity {
    pub(crate) fn start(
        reservation: OrderedCpuCandidateReservation,
        initialized: &InitializedCandidateColorTarget,
        writes: &[CompletedWrite],
    ) -> Result<Self, TargetError> {
        reservation.validate(initialized)?;
        Ok(Self {
            key: initialized.candidate.key,
            first_predecessor: initialized.candidate.predecessor,
            tail_generation: initialized.candidate.generation,
            tail_predecessor: initialized.candidate.predecessor,
            written_ranges: writes.iter().map(color_range).collect(),
        })
    }

    pub(crate) fn append(
        mut self,
        reservation: OrderedCpuCandidateReservation,
        initialized: &InitializedCandidateColorTarget,
        writes: &[CompletedWrite],
    ) -> Result<Self, TargetError> {
        reservation.validate(initialized)?;
        let expected_predecessor = Some(self.tail_generation);
        if initialized.candidate.key != self.key
            || initialized.candidate.predecessor != expected_predecessor
        {
            return Err(TargetError::DiscontinuousTaskColorSegment {
                expected_key: self.key,
                actual_key: initialized.candidate.key,
                expected_predecessor,
                actual_predecessor: initialized.candidate.predecessor,
            });
        }
        self.tail_generation = initialized.candidate.generation;
        self.tail_predecessor = initialized.candidate.predecessor;
        self.written_ranges.extend(writes.iter().map(color_range));
        Ok(self)
    }

    pub(crate) fn finish(
        self,
        final_checkpoint: InitializedCandidateColorTarget,
    ) -> Result<OwnedTaskColorSegment, TargetError> {
        if final_checkpoint.candidate.key != self.key
            || final_checkpoint.candidate.generation != self.tail_generation
            || final_checkpoint.candidate.predecessor != self.tail_predecessor
        {
            return Err(TargetError::OrderedCpuCandidateMismatch {
                expected_key: self.key,
                actual_key: final_checkpoint.candidate.key,
                expected_generation: self.tail_generation,
                actual_generation: final_checkpoint.candidate.generation,
                expected_predecessor: self.tail_predecessor,
                actual_predecessor: final_checkpoint.candidate.predecessor,
            });
        }
        Ok(OwnedTaskColorSegment {
            first_predecessor: self.first_predecessor,
            final_checkpoint,
            written_ranges: self.written_ranges,
        })
    }
}

impl<'a> CompletedTaskColorSegment<'a> {
    pub(crate) fn new(first: &'a InitializedCandidateColorTarget) -> Self {
        Self {
            key: first.candidate.key,
            first_predecessor: first.candidate.predecessor,
            final_checkpoint: first,
        }
    }

    pub(crate) fn append(
        &mut self,
        next: &'a InitializedCandidateColorTarget,
    ) -> Result<(), TargetError> {
        let expected_predecessor = Some(self.final_checkpoint.candidate.generation);
        if next.candidate.key != self.key || next.candidate.predecessor != expected_predecessor {
            return Err(TargetError::DiscontinuousTaskColorSegment {
                expected_key: self.key,
                actual_key: next.candidate.key,
                expected_predecessor,
                actual_predecessor: next.candidate.predecessor,
            });
        }
        self.final_checkpoint = next;
        Ok(())
    }
}

impl ColorTargetExecutionBatch {
    pub(crate) fn new() -> Self {
        Self {
            reserved: Vec::new(),
        }
    }

    pub(crate) fn begin_candidate(
        &mut self,
        registry: &ColorTargetRegistry,
        key: ColorTargetKey,
    ) -> Result<(CandidateColorTarget, TaskColorInput), TargetError> {
        let (candidate, input) = self.preview_candidate(registry, key)?;
        self.reserved.push(ReservedColorTargetGeneration {
            key: candidate.key,
            generation: candidate.generation,
        });
        Ok((candidate, input))
    }

    /// Derives the next task-private generation without reserving it.
    ///
    /// Deferred compute admission uses this value before it decides whether
    /// the member belongs to a device segment. A rejected member can therefore
    /// take the ordered CPU path without leaving a generation reservation that
    /// only a compute completion could redeem.
    pub(crate) fn preview_candidate(
        &self,
        registry: &ColorTargetRegistry,
        key: ColorTargetKey,
    ) -> Result<(CandidateColorTarget, TaskColorInput), TargetError> {
        registry.ensure_layout(key)?;
        // Publication redeems reservations in order, so a predecessor-less
        // candidate is checked against the watermark and resident set its
        // earlier reservations leave behind, not the registry's current ones.
        let mut projection = registry.projection();
        for (index, reserved) in self.reserved.iter().enumerate() {
            let earlier = &self.reserved[..=index];
            projection
                .install(registry.capacity, *reserved, |held| {
                    registry.is_pinned(held) || earlier.iter().any(|r| r.key == held)
                })
                .map_err(|cause| registry.full(reserved.key, cause))?;
        }
        let fresh = || -> Result<CandidateColorTarget, TargetError> {
            Ok(CandidateColorTarget {
                key,
                generation: fresh_generation_above(projection.watermark, key)?,
                predecessor: None,
            })
        };
        let latest_overlapping = self
            .reserved
            .iter()
            .rev()
            .find(|candidate| ranges_overlap(candidate.key.range, key.range));
        let (candidate, input) = match latest_overlapping {
            Some(previous) if previous.key == key => (
                CandidateColorTarget {
                    key,
                    generation: previous.generation.successor(key)?,
                    predecessor: Some(previous.generation),
                },
                TaskColorInput::PriorTaskCheckpoint,
            ),
            // `previous` installs before this candidate and supersedes any
            // resident of `key`, so the candidate has no predecessor.
            Some(previous) => (
                fresh()?,
                TaskColorInput::SupersededInTask { by: previous.key },
            ),
            // No reservation overlaps `key`, so none supersedes its resident;
            // an earlier reservation's capacity eviction may still have
            // dropped it, and then the candidate seeds from guest memory.
            None => (
                match projection.generation_of(key) {
                    Some(resident) => CandidateColorTarget {
                        key,
                        generation: resident.successor(key)?,
                        predecessor: Some(resident),
                    },
                    None => fresh()?,
                },
                TaskColorInput::DurableRegistry,
            ),
        };
        let reserved = &self.reserved;
        projection
            .install(
                registry.capacity,
                ReservedColorTargetGeneration {
                    key,
                    generation: candidate.generation,
                },
                |held| registry.is_pinned(held) || reserved.iter().any(|r| r.key == held),
            )
            .map_err(|cause| registry.full(key, cause))?;
        Ok((candidate, input))
    }
}

pub(crate) const fn physical_ranges_overlap(a: PhysicalRange, b: PhysicalRange) -> bool {
    let a_start = a.start().get();
    let a_end = a_start.saturating_add(a.len());
    let b_start = b.start().get();
    let b_end = b_start.saturating_add(b.len());
    a_start < b_end && b_start < a_end
}

/// RDP memory state that has no guest-visible byte: the ninth bits behind
/// color writes and the working Z behind depth writes. Pixels themselves are
/// in RDRAM once the backend has synchronized it.
#[derive(Clone)]
pub(crate) struct SavedRdpMemory {
    layout: PhysicalMemoryLayout,
    hidden_coverage: Arc<RdramHiddenCoverage>,
    depth_buffers: Arc<RdramDepthBuffers>,
}

impl SavedRdpMemory {
    pub(crate) const fn layout(&self) -> PhysicalMemoryLayout {
        self.layout
    }
}

impl fn64_runtime::state_codec::StateCodec for SavedRdpMemory {
    fn encode(&self, out: &mut Vec<u8>) {
        crate::state::save_codec::encode_layout(self.layout, out);
        self.hidden_coverage.encode_pages(out);
        self.depth_buffers.surfaces.len().encode(out);
        for (address, surface) in &self.depth_buffers.surfaces {
            address.encode(out);
            surface.extent.width.encode(out);
            surface.extent.height.encode(out);
            for cell in surface.cells.iter() {
                // Z is 18 bits and the DeltaZ exponent four.
                (cell.z | u32::from(cell.dz) << 18 | (cell.source as u32) << 22).encode(out);
            }
        }
    }

    fn decode(
        input: &mut fn64_runtime::state_codec::StateReader<'_>,
    ) -> Result<Self, fn64_runtime::state_codec::StateDecodeError> {
        use fn64_runtime::state_codec::StateDecodeError;
        let layout = crate::state::save_codec::decode_layout(input)?;
        let hidden_coverage = Arc::new(RdramHiddenCoverage::decode_pages(layout, input)?);
        let mut depth_buffers = RdramDepthBuffers::default();
        for _ in 0..usize::decode(input)? {
            let address = u32::decode(input)?;
            let (width, height) = <(u32, u32)>::decode(input)?;
            let extent = ColorTargetExtent::try_new(width, height)
                .ok()
                .filter(|extent| u64::from(extent.pixels()) * 2 <= u64::from(layout.bytes()))
                .ok_or(StateDecodeError::InvalidValue {
                    what: "depth surface extent",
                    value: u64::from(width) << 32 | u64::from(height),
                })?;
            let cells = (0..extent.pixels())
                .map(|_| {
                    let packed = u32::decode(input)?;
                    let source = match packed >> 22 {
                        0 => DepthCellSource::Image,
                        // Drawn by a lane that tracks no stale Z image, so no
                        // flush reached it. Kept as it was.
                        1 => DepthCellSource::DrawnPending,
                        2 => DepthCellSource::DrawnSynced,
                        _ => {
                            return Err(StateDecodeError::InvalidValue {
                                what: "resident depth cell",
                                value: u64::from(packed),
                            })
                        }
                    };
                    Ok(DepthCell { z: packed & 0x3_ffff, dz: (packed >> 18 & 0xf) as u8, source })
                })
                .collect::<Result<Vec<_>, _>>()?;
            depth_buffers
                .surfaces
                .insert(address, DepthSurface { extent, cells: Arc::new(cells) });
        }
        Ok(Self { layout, hidden_coverage, depth_buffers: Arc::new(depth_buffers) })
    }

    fn shape(out: &mut String) {
        out.push_str("SavedRdpMemory{");
        out.push_str(crate::state::save_codec::LAYOUT_SHAPE);
        RdramHiddenCoverage::pages_shape(out);
        out.push_str(
            "depth:list<address:u32,width:u32,height:u32,\
             width*height u32 as z:18,dz:4,source(0=>Image,1=>DrawnPending,2=>DrawnSynced)>,}",
        );
    }
}

impl ColorTargetRegistry {
    pub fn try_new(layout: PhysicalMemoryLayout, capacity: usize) -> Result<Self, TargetError> {
        let capacity = NonZeroUsize::new(capacity).ok_or(TargetError::ZeroRegistryCapacity)?;
        Ok(Self {
            layout,
            capacity,
            residents: Vec::with_capacity(capacity.get()),
            retired_watermark: 0,
            transaction_pins: Vec::new(),
            hidden_coverage: Arc::new(RdramHiddenCoverage::new(layout)),
            depth_buffers: Arc::new(RdramDepthBuffers::default()),
        })
    }

    /// Requires every GPU-resident colour and depth image to be in guest RDRAM.
    pub(crate) fn save_rdp_memory(&self) -> SavedRdpMemory {
        SavedRdpMemory {
            layout: self.layout,
            hidden_coverage: Arc::clone(&self.hidden_coverage),
            depth_buffers: Arc::clone(&self.depth_buffers),
        }
    }

    /// Replace the hidden RDP memory and drop every resident, so the next draw
    /// of each target seeds from the loaded RDRAM. Generations keep rising.
    pub(crate) fn load_rdp_memory(&mut self, saved: SavedRdpMemory) {
        for resident in self.residents.drain(..) {
            self.retired_watermark = self.retired_watermark.max(resident.generation.get());
        }
        self.transaction_pins.clear();
        self.layout = saved.layout;
        self.hidden_coverage = saved.hidden_coverage;
        self.depth_buffers = saved.depth_buffers;
    }

    fn resident_generation(&self, key: ColorTargetKey) -> Option<TargetGeneration> {
        self.residents
            .iter()
            .find(|resident| resident.key == key)
            .map(|resident| resident.generation)
    }

    fn ensure_layout(&self, key: ColorTargetKey) -> Result<(), TargetError> {
        if key.address.layout() != self.layout {
            return Err(TargetError::MemoryLayoutMismatch {
                registry_bytes: self.layout.bytes(),
                target_bytes: key.address.layout().bytes(),
            });
        }
        Ok(())
    }

    fn projection(&self) -> ResidencyProjection {
        ResidencyProjection {
            residents: self
                .residents
                .iter()
                .map(|resident| ProjectedResident {
                    key: resident.key,
                    generation: resident.generation,
                    evictable: resident.evictable(),
                })
                .collect(),
            watermark: self.retired_watermark,
        }
    }

    fn is_pinned(&self, key: ColorTargetKey) -> bool {
        self.transaction_pins.contains(&key)
    }

    const fn full(&self, candidate: ColorTargetKey, cause: RegistryFullCause) -> TargetError {
        TargetError::RegistryFull {
            capacity: self.capacity.get(),
            candidate,
            cause,
        }
    }

    /// Pins every key the transaction just planned writes, replacing the
    /// previous transaction's pins. Capacity eviction never drops a pinned
    /// resident.
    pub(crate) fn pin_transaction_targets(&mut self, keys: &[ColorTargetKey]) {
        self.transaction_pins.clear();
        for &key in keys {
            if !self.transaction_pins.contains(&key) {
                self.transaction_pins.push(key);
            }
        }
    }

    /// Records that `key`'s resident holds bytes guest RDRAM does not have
    /// yet, so capacity eviction must not drop it.
    pub(crate) fn mark_resident_ahead_of_rdram(&mut self, key: ColorTargetKey) {
        if let Some(resident) = self.residents.iter_mut().find(|resident| resident.key == key) {
            resident.rdram = ResidentRdram::AheadOfRdram;
        }
    }

    /// Records that guest RDRAM now holds every byte of `key`'s resident.
    pub(crate) fn mark_resident_rdram_committed(&mut self, key: ColorTargetKey) {
        if let Some(resident) = self.residents.iter_mut().find(|resident| resident.key == key) {
            resident.rdram = ResidentRdram::Committed;
        }
    }

    /// Rejects a candidate that no longer chains from the live registry: its
    /// predecessor is not the resident generation, or it has no predecessor
    /// and an eviction since it was planned has reached its generation.
    fn validate_install(
        &self,
        key: ColorTargetKey,
        generation: TargetGeneration,
        predecessor: Option<TargetGeneration>,
    ) -> Result<(), TargetError> {
        let actual = self.resident_generation(key);
        let retired_since_planned =
            predecessor.is_none() && generation.get() <= self.retired_watermark;
        if actual != predecessor || retired_since_planned {
            return Err(TargetError::StaleCandidateGeneration {
                key,
                expected_predecessor: predecessor,
                actual_resident: actual,
            });
        }
        if actual.is_none() {
            self.ensure_capacity_for(key)?;
        }
        Ok(())
    }

    /// Proves `key` can be installed: it is resident, a resident it
    /// supersedes frees a slot, a slot is free, an unpinned committed
    /// resident can be evicted for it, or the transaction holds every
    /// resident.
    fn ensure_capacity_for(&self, key: ColorTargetKey) -> Result<(), TargetError> {
        let survivors = || {
            self.residents
                .iter()
                .filter(move |resident| {
                    resident.key == key || !ranges_overlap(resident.key.range, key.range)
                })
        };
        if survivors().any(|resident| resident.key == key)
            || survivors().count() < self.capacity.get()
        {
            return Ok(());
        }
        capacity_victim(
            survivors().map(|resident| (resident.key, resident.evictable())),
            |held| held == key || self.is_pinned(held),
        )
        .map(|_| ())
        .map_err(|cause| self.full(key, cause))
    }

    /// Removes every resident of a different key overlapping `key` and
    /// returns `key`'s slot if it is resident.
    fn supersede_overlapping(&mut self, key: ColorTargetKey) -> Option<usize> {
        let mut index = 0;
        while index < self.residents.len() {
            let resident = &self.residents[index];
            if resident.key == key || !ranges_overlap(resident.key.range, key.range) {
                index += 1;
                continue;
            }
            self.retire_resident(index);
        }
        self.residents
            .iter()
            .position(|resident| resident.key == key)
    }

    /// Drops one resident whose bytes guest RDRAM already holds, raising the
    /// retired watermark past it. An RGBA16 resident leaves its bytes as the
    /// depth source for whatever part of its footprint no depth surface holds.
    /// Hidden coverage lives in `hidden_coverage`, keyed by RDRAM address, so
    /// it outlives the resident.
    fn retire_resident(&mut self, index: usize) {
        let evicted = self.residents.remove(index);
        self.retired_watermark = self.retired_watermark.max(evicted.generation.get());
        self.retain_depth_source(&evicted);
    }

    fn retain_depth_source(&mut self, evicted: &ResidentColorTarget) {
        let key = evicted.key;
        if key.format != ColorTargetFormat::Rgba16 {
            return;
        }
        let Some(device_bytes) = evicted.try_device_bytes() else {
            return;
        };
        let address = key.address.get();
        let mut cells = unpack_fill_depth_bytes(&device_bytes.device_bytes()[..key.range.len() as usize]);
        for (&addr, surface) in &self.depth_buffers.surfaces {
            copy_shared_depth((address, &mut cells), (addr, &surface.cells));
        }
        // A longer image at the same address already holds these cells.
        if self.depth_at(address).is_some_and(|(held, _)| held.pixels() >= key.resident_pixels()) {
            return;
        }
        Arc::make_mut(&mut self.depth_buffers).publish(
            address,
            DepthSurface {
                extent: key.resident_extent(),
                cells: Arc::new(cells),
            },
        );
    }

    /// Installs `next` as the most recently installed resident, superseding
    /// overlapping residents of other keys and, if `next`'s key is new and
    /// the registry is full, evicting the capacity victim if one exists. Callers have
    /// already validated predecessor and capacity (`ensure_capacity_for`),
    /// with the same victim rule `ResidencyProjection::install` planned.
    fn install_resident_index(&mut self, next: ResidentColorTarget) -> usize {
        match self.supersede_overlapping(next.key) {
            Some(index) => {
                self.residents.remove(index);
            }
            None if self.residents.len() >= self.capacity.get() => {
                let key = next.key;
                let victim = capacity_victim(
                    self.residents
                        .iter()
                        .map(|resident| (resident.key, resident.evictable())),
                    |held| held == key || self.is_pinned(held),
                )
                .unwrap_or_else(|cause| {
                    panic!(
                        "color-target install preflight must have proven an evictable resident \
                         for {key:?}: {cause}"
                    )
                });
                if let Some(victim) = victim {
                    self.retire_resident(victim);
                }
            }
            None => {}
        }
        self.residents.push(next);
        self.residents.len() - 1
    }

    pub(crate) fn depth_at(&self, address: u32) -> Option<(ColorTargetExtent, &[DepthCell])> {
        self.depth_buffers
            .surfaces
            .get(&address)
            .map(|surface| (surface.extent, surface.cells.as_slice()))
    }

    pub(crate) fn depth_surface(
        &self,
        address: u32,
        extent: ColorTargetExtent,
    ) -> Option<&[DepthCell]> {
        self.depth_at(address)?.1.get(..extent.pixels() as usize)
    }

    /// Replaces the halfwords of a colour writeback that a triangle has since
    /// redrawn as Z. A colour resident keeps its clear bytes under newer
    /// triangle depth, and guest RDRAM holds only the newest write.
    pub(crate) fn overlay_drawn_depth(&self, range: PhysicalRange, bytes: &mut [u8]) {
        let (start, end) = (range.start().get(), range.end());
        for (&addr, surface) in &self.depth_buffers.surfaces {
            let first = start.saturating_sub(addr).div_ceil(2) as usize;
            for (index, cell) in surface.cells.iter().enumerate().skip(first) {
                let at = addr + index as u32 * 2;
                if at + 2 > end {
                    break;
                }
                if cell.is_drawn() {
                    let offset = (at - start) as usize;
                    bytes[offset..offset + 2].copy_from_slice(&cell.visible_bytes());
                }
            }
        }
    }

    fn supersede_depth_with_deferred_color(
        &mut self,
        key: ColorTargetKey,
        writes: &[CompletedWrite],
    ) {
        if !self.depth_buffers.surfaces.is_empty() {
            Arc::make_mut(&mut self.depth_buffers)
                .await_deferred_color(key, writes.iter().map(color_range));
        }
    }

    /// Takes every drawn cell in `range` that guest RDRAM lacks, as
    /// `(guest address, bytes)` runs, and marks it synced. No other cell yields
    /// bytes, so a depth writeback cannot reach memory the RDP did not draw.
    pub(crate) fn take_pending_depth(&mut self, range: PhysicalRange) -> Vec<(u32, Vec<u8>)> {
        let (start, end) = (range.start().get(), range.end());
        let mut runs: Vec<(u32, Vec<u8>)> = Vec::new();
        for (&addr, surface) in &mut Arc::make_mut(&mut self.depth_buffers).surfaces {
            let span = depth_cell_span(addr, surface.cells.len(), start, end);
            if !surface.cells[span.clone()].iter().any(|cell| cell.is_pending()) {
                continue;
            }
            let first = span.start;
            for (index, cell) in Arc::make_mut(&mut surface.cells)[span].iter_mut().enumerate() {
                if !cell.is_pending() {
                    continue;
                }
                let at = addr + (first + index) as u32 * 2;
                match runs.last_mut() {
                    Some((start, bytes)) if *start + bytes.len() as u32 == at => {
                        bytes.extend_from_slice(&cell.visible_bytes());
                    }
                    _ => runs.push((at, cell.visible_bytes().to_vec())),
                }
                *cell = cell.synced();
            }
        }
        runs
    }

    pub(crate) fn publish_depth_surface(&mut self, staged: &StagedDepthSurface) {
        Arc::make_mut(&mut self.depth_buffers).publish(
            staged.address,
            DepthSurface {
                extent: staged.extent,
                cells: Arc::clone(&staged.cells),
            },
        );
    }

    /// Fills `cells`, a depth image at `address`, from every colour resident
    /// and depth surface that shares its memory.
    pub(crate) fn seed_shared_depth(&self, address: u32, cells: &mut [DepthCell]) {
        // Residents never overlap one another, and depth surfaces already hold
        // every colour write made over them.
        for resident in &self.residents {
            if let Some(bytes) = resident.try_device_bytes() {
                let start = resident.key.address.get();
                overlay_color_on_depth(cells, address, start, bytes.device_bytes());
            }
        }
        for (&addr, surface) in &self.depth_buffers.surfaces {
            copy_shared_depth((address, cells), (addr, &surface.cells));
        }
    }

    pub const fn layout(&self) -> PhysicalMemoryLayout {
        self.layout
    }

    pub(crate) fn hidden_coverage(&self) -> Arc<RdramHiddenCoverage> {
        Arc::clone(&self.hidden_coverage)
    }

    pub(crate) fn hidden_coverage_ref(&self) -> &RdramHiddenCoverage {
        &self.hidden_coverage
    }

    #[cfg(test)]
    pub(crate) fn project_coverage(&self, key: ColorTargetKey, bytes: &[u8]) -> ColorCoverageState {
        self.hidden_coverage.project(key, bytes)
    }

    /// Residents in install order, least recently installed first.
    pub fn residents(&self) -> &[ResidentColorTarget] {
        &self.residents
    }

    #[cfg(test)]
    pub(crate) const fn retired_watermark(&self) -> u64 {
        self.retired_watermark
    }

    /// Commits an HLE-executed target write against this registry: evicts every
    /// resident color target and depth surface whose RDRAM footprint overlaps
    /// `range`, and applies the pre-validated [`HiddenCoveragePublication`] so
    /// RGBA16 hidden coverage never stays stale after an HLE fill.
    pub(crate) fn commit_hle_target_write(
        &mut self,
        range: PhysicalRange,
        hidden_publication: &HiddenCoveragePublication,
    ) {
        let mut index = 0;
        while index < self.residents.len() {
            if !physical_ranges_overlap(self.residents[index].key.range(), range) {
                index += 1;
                continue;
            }
            let evicted = self.residents.remove(index);
            self.retired_watermark = self.retired_watermark.max(evicted.generation.get());
        }
        let range_start = range.start().get();
        let range_end = range_start.saturating_add(range.len());
        let buffers = Arc::make_mut(&mut self.depth_buffers);
        buffers.surfaces.retain(|&addr, existing| {
            let existing_end = addr.saturating_add(existing.extent.pixels().saturating_mul(2));
            !(addr < range_end && range_start < existing_end)
        });
        hidden_publication.apply_ref(Arc::make_mut(&mut self.hidden_coverage));
    }

    pub(crate) fn commit_hle_depth_write(
        &mut self,
        range: PhysicalRange,
        z_key: crate::targets::rdp_raster::ZBufferKey,
        cells: &[DepthCell],
    ) {
        self.residents
            .retain(|resident| !physical_ranges_overlap(resident.key.range(), range));
        let range_start = range.start().get();
        let range_end = range_start.saturating_add(range.len());
        let buffers = Arc::make_mut(&mut self.depth_buffers);
        buffers.surfaces.retain(|&addr, existing| {
            let existing_end = addr.saturating_add(existing.extent.pixels().saturating_mul(2));
            !(addr < range_end && range_start < existing_end)
        });
        buffers.surfaces.insert(
            z_key.address().get(),
            DepthSurface {
                extent: z_key.extent(),
                // The HLE commit writes this image to guest RDRAM itself.
                cells: Arc::new(cells.iter().map(|cell| cell.synced()).collect()),
            },
        );
    }

    pub fn begin_candidate(
        &self,
        key: ColorTargetKey,
    ) -> Result<CandidateColorTarget, TargetError> {
        self.ensure_layout(key)?;

        if let Some(resident) = self.resident_generation(key) {
            return Ok(CandidateColorTarget {
                key,
                generation: resident.successor(key)?,
                predecessor: Some(resident),
            });
        }

        self.ensure_capacity_for(key)?;
        let generation = fresh_generation_above(self.retired_watermark, key)?;
        Ok(CandidateColorTarget {
            key,
            generation,
            predecessor: None,
        })
    }

    pub fn commit_initialized(
        &mut self,
        initialized: InitializedCandidateColorTarget,
    ) -> Result<&ResidentColorTarget, TargetError> {
        Ok(self.prepare_publication(initialized)?.publish(None))
    }

    /// Installs the final task-private view of a completed compute segment
    /// without duplicating any intermediate framebuffer. The segment proof
    /// validates every generation edge before this method validates its head
    /// against the registry. Publication authority remains move-only in each
    /// member's pending token.
    pub(crate) fn commit_task_shadow_segment(
        &mut self,
        segment: CompletedTaskColorSegment<'_>,
        writes: impl Iterator<Item = CompletedWrite> + Clone,
    ) -> Result<&ResidentColorTarget, TargetError> {
        let key = segment.key;
        let initialized = segment.final_checkpoint;
        self.validate_install(
            key,
            initialized.candidate.generation,
            segment.first_predecessor,
        )?;
        let next = ResidentColorTarget {
            key,
            generation: initialized.candidate.generation,
            initialized: initialized.proof,
            storage: ResidentColorStorage::HostMaterialized {
                device_bytes: initialized.device_bytes.clone(),
                coverage: initialized.coverage.clone(),
            },
            rdram: ResidentRdram::Committed,
            hidden_fully_published: false,
        };
        let index = self.install_resident_index(next);
        if !self.depth_buffers.surfaces.is_empty() {
            if let Some(device_bytes) = self.residents[index].try_device_bytes() {
                let bytes = device_bytes.device_bytes();
                Arc::make_mut(&mut self.depth_buffers)
                    .sync_on_color_ranges(key, bytes, writes.map(|write| color_range(&write)));
            }
        }
        Ok(&self.residents[index])
    }

    /// Installs a deferred GPU-resident color target into a task-private shadow
    /// registry so subsequent members of the same task batch chain generations
    /// accurately with 0 host-byte allocations.
    pub(crate) fn commit_task_shadow_deferred(
        &mut self,
        deferred: &DeferredGpuTargetPublication,
        writes: &[CompletedWrite],
    ) -> Result<&ResidentColorTarget, TargetError> {
        let key = deferred.candidate.key;
        let generation = deferred.candidate.generation;
        self.validate_install(key, generation, deferred.candidate.predecessor)?;
        let rect = deferred.rectangle;
        let next = ResidentColorTarget {
            key,
            generation,
            initialized: InitializedRegionProof {
                range: key.range(),
                rows: rect.height(),
                covered: rect,
                generation,
            },
            storage: ResidentColorStorage::GpuResidentDeferred {
                surface_generation: deferred.surface_generation,
            },
            rdram: ResidentRdram::AheadOfRdram,
            hidden_fully_published: false,
        };
        let index = self.install_resident_index(next);
        self.supersede_depth_with_deferred_color(key, writes);
        Ok(&self.residents[index])
    }

    /// Installs an ordered CPU segment's final accumulator by move. Every
    /// intermediate generation remains represented by its sparse publication
    /// capability; only the final private execution view belongs here.
    pub(crate) fn commit_owned_task_shadow_segment(
        &mut self,
        segment: OwnedTaskColorSegment,
    ) -> Result<&ResidentColorTarget, TargetError> {
        let prepared = self.prepare_owned_task_shadow_install(segment)?;
        Ok(self.install_prepared_owned_task_shadow(prepared))
    }

    pub(crate) fn prepare_owned_task_shadow_install(
        &self,
        segment: OwnedTaskColorSegment,
    ) -> Result<PreparedOwnedTaskShadowInstall, TargetError> {
        let initialized = segment.final_checkpoint;
        let key = initialized.candidate.key;
        self.validate_install(
            key,
            initialized.candidate.generation,
            segment.first_predecessor,
        )?;
        let actual = self.resident_generation(key);
        let next = ResidentColorTarget {
            key,
            generation: initialized.candidate.generation,
            initialized: initialized.proof,
            storage: ResidentColorStorage::HostMaterialized {
                device_bytes: initialized.device_bytes,
                coverage: initialized.coverage,
            },
            rdram: ResidentRdram::Committed,
            hidden_fully_published: false,
        };
        Ok(PreparedOwnedTaskShadowInstall {
            expected_resident: actual,
            expected_len: self.residents.len(),
            expected_watermark: self.retired_watermark,
            written_ranges: segment.written_ranges,
            next,
        })
    }

    pub(crate) fn install_prepared_owned_task_shadow(
        &mut self,
        prepared: PreparedOwnedTaskShadowInstall,
    ) -> &ResidentColorTarget {
        let key = prepared.next.key;
        assert!(
            self.residents.len() == prepared.expected_len
                && self.retired_watermark == prepared.expected_watermark
                && self.resident_generation(key) == prepared.expected_resident,
            "prepared task-shadow install requires the preflighted live registry"
        );
        let index = self.install_resident_index(prepared.next);
        if !self.depth_buffers.surfaces.is_empty() {
            if let Some(device_bytes) = self.residents[index].try_device_bytes() {
                let bytes = device_bytes.device_bytes();
                let depth_buffers = Arc::make_mut(&mut self.depth_buffers);
                depth_buffers.sync_on_color_ranges(key, bytes, prepared.written_ranges.iter().copied());
            }
        }
        &self.residents[index]
    }

    /// Applies one sparse packet checkpoint after that packet's guest commit.
    /// A first-generation checkpoint starts from the complete image its member
    /// executed against (guest seed plus earlier transaction writes); a
    /// successor patches the exact prior resident bytes.
    pub(crate) fn commit_sparse_checkpoint(
        &mut self,
        mut checkpoint: SparseInitializedColorCheckpoint,
    ) -> Result<&ResidentColorTarget, TargetError> {
        let key = checkpoint.key;
        self.validate_install(key, checkpoint.generation, checkpoint.predecessor)?;
        let index = self
            .residents
            .iter()
            .position(|resident| resident.key == key);

        let prior_hidden_full = index.is_some_and(|i| self.residents[i].hidden_fully_published);
        let (mut bytes, mut coverage) = match index {
            Some(index) => match &mut self.residents[index].storage {
                ResidentColorStorage::HostMaterialized {
                    device_bytes,
                    coverage,
                } => (device_bytes.take_vec(), coverage.take_plane()),
                ResidentColorStorage::GpuResidentDeferred { .. } => panic!(
                    "commit_sparse_checkpoint requires a host-materialized predecessor for {key:?}"
                ),
            },
            // Only the test-only row-bin sealer builds a first generation
            // without its executed image.
            None => checkpoint.first_generation_base.take().map_or_else(
                || {
                    (
                        vec![0; key.range().len() as usize],
                        ColorCoverageState::unknown(key.extent()),
                    )
                },
                |(bytes, coverage)| {
                    (
                        Arc::try_unwrap(bytes).unwrap_or_else(|arc| (*arc).clone()),
                        coverage,
                    )
                },
            ),
        };
        let base = key.address().get();
        let bpp = key.format().bytes_per_pixel() as usize;
        let mut cells = checkpoint.coverage.as_ref();
        for patch in &checkpoint.patches {
            let start = sparse_byte_offset(patch.write, base);
            let end = start + patch.bytes.len();
            bytes[start..end].copy_from_slice(&patch.bytes);
            let (patch_cells, remaining) = cells.split_at(patch.bytes.len() / bpp);
            coverage.copy_patch(start / bpp, patch_cells);
            cells = remaining;
        }
        debug_assert!(cells.is_empty());
        checkpoint
            .hidden
            .apply_ref(Arc::make_mut(&mut self.hidden_coverage));
        let next = ResidentColorTarget {
            key,
            generation: checkpoint.generation,
            initialized: checkpoint.proof,
            storage: ResidentColorStorage::HostMaterialized {
                device_bytes: DeviceColorBytes::from_vec_unchecked(
                    key,
                    checkpoint.generation,
                    key.format(),
                    bytes,
                ),
                coverage,
            },
            rdram: ResidentRdram::Committed,
            hidden_fully_published: prior_hidden_full,
        };
        let installed = self.install_resident_index(next);
        if !self.depth_buffers.surfaces.is_empty() {
            let bytes = self.residents[installed]
                .try_device_bytes()
                .expect("a sparse checkpoint installs host-materialized bytes")
                .device_bytes();
            Arc::make_mut(&mut self.depth_buffers).sync_on_color_ranges(
                key,
                bytes,
                checkpoint.patches.iter().map(|patch| color_range(&patch.write)),
            );
        }
        Ok(&self.residents[installed])
    }

    pub(crate) fn prepare_publication(
        &mut self,
        initialized: InitializedCandidateColorTarget,
    ) -> Result<ResidentPublication<'_>, TargetError> {
        RdramHiddenCoverage::validate_full(
            initialized.key(),
            initialized.device_bytes().device_bytes(),
            &initialized.coverage,
        )?;
        self.validate_install(
            initialized.candidate.key,
            initialized.candidate.generation,
            initialized.candidate.predecessor,
        )?;
        Ok(ResidentPublication {
            registry: self,
            initialized,
            hidden_ranges: None,
        })
    }

    /// Prevalidates publication for a member whose exact journal-declared
    /// `writes` are known. When this generation chains directly from a
    /// host-materialized predecessor whose full footprint is already published
    /// in `RdramHiddenCoverage`, only the coalesced written byte spans are
    /// validated and updated on commit (untouched pixels are bit-identical to
    /// the resident predecessor). First generations or successors of
    /// sparse-only residents validate and publish the full target.
    pub(crate) fn prepare_publication_for_writes(
        &mut self,
        mut initialized: InitializedCandidateColorTarget,
        writes: &[CompletedWrite],
    ) -> Result<ResidentPublication<'_>, TargetError> {
        let key = initialized.candidate.key;
        self.validate_install(
            key,
            initialized.candidate.generation,
            initialized.candidate.predecessor,
        )?;
        let can_use_written_spans = initialized.candidate.predecessor.is_some()
            && self.residents.iter().any(|resident| {
                resident.key == key
                    && resident.hidden_fully_published
                    && resident.try_device_bytes().is_some()
            });
        let prevalidated = core::mem::replace(
            &mut initialized.prevalidated_hidden,
            PrevalidatedHiddenCoverage::Unchecked,
        );
        let hidden_ranges = if can_use_written_spans {
            match prevalidated {
                PrevalidatedHiddenCoverage::WrittenRangesValidated(ranges) => Some(ranges),
                PrevalidatedHiddenCoverage::FullValidated
                | PrevalidatedHiddenCoverage::Unchecked => {
                    let ranges = coalesce_target_write_ranges(key, writes)?;
                    RdramHiddenCoverage::validate_ranges(
                        key,
                        initialized.device_bytes().device_bytes(),
                        &initialized.coverage,
                        &ranges,
                    )?;
                    Some(ranges)
                }
            }
        } else {
            match prevalidated {
                PrevalidatedHiddenCoverage::FullValidated => {}
                PrevalidatedHiddenCoverage::WrittenRangesValidated(_)
                | PrevalidatedHiddenCoverage::Unchecked => {
                    RdramHiddenCoverage::validate_full(
                        key,
                        initialized.device_bytes().device_bytes(),
                        &initialized.coverage,
                    )?;
                }
            }
            None
        };
        Ok(ResidentPublication {
            registry: self,
            initialized,
            hidden_ranges,
        })
    }

    /// Prevalidates publication of a deferred GPU-resident color target with
    /// 0 host-byte allocations.
    pub(crate) fn prepare_deferred_gpu_publication(
        &mut self,
        deferred: DeferredGpuTargetPublication,
    ) -> Result<DeferredGpuResidentPublication<'_>, TargetError> {
        self.validate_install(
            deferred.candidate.key,
            deferred.candidate.generation,
            deferred.candidate.predecessor,
        )?;
        Ok(DeferredGpuResidentPublication {
            registry: self,
            deferred,
        })
    }

    /// Transitions an existing `GpuResidentDeferred` resident for `key` to
    /// Upgrades a [`ResidentColorStorage::GpuResidentDeferred`] resident to
    /// `HostMaterialized` in place after a lazy fence-guarded readback from
    /// `GpuRdpRasterSession`, preserving its exact `TargetGeneration` and
    /// updating `RdramHiddenCoverage` and `RdramDepthBuffers`.
    ///
    /// Fails loudly with [`TargetError::DeferredSurfaceGenerationMismatch`] if
    /// the resident is deferred with a different surface generation.
    pub(crate) fn materialize_deferred_resident(
        &mut self,
        key: ColorTargetKey,
        expected_surface_gen: crate::targets::rdp_raster::SurfaceGeneration,
        bytes: Vec<u8>,
        coverage: ColorCoverageState,
    ) -> Result<DeferredMaterializeOutcome, TargetError> {
        let Some(index) = self
            .residents
            .iter()
            .position(|resident| resident.key == key)
        else {
            return Ok(DeferredMaterializeOutcome::NotResident);
        };
        let ResidentColorStorage::GpuResidentDeferred { surface_generation } =
            self.residents[index].storage
        else {
            return Ok(DeferredMaterializeOutcome::AlreadyHostMaterialized);
        };
        if surface_generation != expected_surface_gen {
            return Err(TargetError::DeferredSurfaceGenerationMismatch {
                key,
                expected: expected_surface_gen.as_u64(),
                actual: surface_generation.as_u64(),
            });
        }
        let generation = self.residents[index].generation;
        let device_bytes = DeviceColorBytes::new_for_fill(key, generation, key.format(), bytes)?;
        RdramHiddenCoverage::validate_full(key, device_bytes.device_bytes(), &coverage)?;
        Arc::make_mut(&mut self.hidden_coverage).apply_validated_full(
            key,
            device_bytes.device_bytes(),
            &coverage,
        );
        if !self.depth_buffers.surfaces.is_empty() {
            Arc::make_mut(&mut self.depth_buffers)
                .resolve_deferred_color(key, device_bytes.device_bytes());
        }
        self.residents[index].storage = ResidentColorStorage::HostMaterialized {
            device_bytes,
            coverage,
        };
        self.residents[index].hidden_fully_published = true;
        Ok(DeferredMaterializeOutcome::Materialized)
    }

    /// Evicts any resident color target whose physical RDRAM range overlaps
    /// `range` (e.g., after an external DMA write overwrote RDRAM bytes).
    pub(crate) fn invalidate_overlapping_range(&mut self, range: PhysicalRange) -> usize {
        let before = self.residents.len();
        self.residents
            .retain(|resident| !ranges_overlap(resident.key.range(), range));
        self.release_drawn_depth(range);
        before - self.residents.len()
    }

    /// An external write owns `range` now. Later writebacks must not replace
    /// it with the triangle depth it overwrote.
    fn release_drawn_depth(&mut self, range: PhysicalRange) {
        let overlaps = |addr: u32, surface: &DepthSurface| {
            RdramDepthBuffers::surface_overlaps(addr, surface.extent, range)
        };
        if !self.depth_buffers.surfaces.iter().any(|(&addr, surface)| overlaps(addr, surface)) {
            return;
        }
        // Keep only the untouched runs. Merely relabeling a drawn cell as
        // image data lets its stale Z mask the next guest read.
        let surfaces = &mut Arc::make_mut(&mut self.depth_buffers).surfaces;
        let mut tails = Vec::new();
        surfaces.retain(|&addr, surface| {
            let cells = &mut surface.cells;
            let span = depth_cell_span(addr, cells.len(), range.start().get(), range.end());
            if span.is_empty() {
                return true;
            }
            if span.end < cells.len() {
                let tail = cells[span.end..].to_vec();
                tails.push((
                    addr + span.end as u32 * 2,
                    DepthSurface {
                        extent: surface.extent.linear_prefix(tail.len() as u32),
                        cells: Arc::new(tail),
                    },
                ));
            }
            if span.start == 0 {
                return false;
            }
            Arc::make_mut(cells).truncate(span.start);
            surface.extent = surface.extent.linear_prefix(span.start as u32);
            true
        });
        for (addr, tail) in tails {
            if surfaces
                .get(&addr)
                .is_none_or(|held| held.cells.len() < tail.cells.len())
            {
                surfaces.insert(addr, tail);
            }
        }
    }
}

/// Strongly-typed outcome of [`ColorTargetRegistry::materialize_deferred_resident`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeferredMaterializeOutcome {
    Materialized,
    AlreadyHostMaterialized,
    NotResident,
}

fn fresh_generation_above(
    watermark: u64,
    key: ColorTargetKey,
) -> Result<TargetGeneration, TargetError> {
    watermark
        .checked_add(1)
        .map(TargetGeneration)
        .ok_or(TargetError::GenerationExhausted {
            key,
            current: TargetGeneration(watermark),
        })
}

fn ranges_overlap(left: PhysicalRange, right: PhysicalRange) -> bool {
    left.start().get() < right.end() && right.start().get() < left.end()
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TargetError {
    #[error("color-target physical range rejected: {0}")]
    Address(ValidationError),
    #[error(
        "unsupported native color-target format {format:?}/{size:?}; M3.3b admits only RGBA16 and RGBA32"
    )]
    UnsupportedColorTargetFormat {
        format: ImageFormat,
        size: PixelSize,
    },
    #[error("color-target extent is empty: {width}x{height}")]
    ZeroExtent { width: u32, height: u32 },
    #[error(
        "color image at {start:#010x} has no complete {row_bytes}-byte row inside installed RDRAM"
    )]
    NoRowInInstalledRdram { start: u32, row_bytes: u32 },
    #[error("color-target pixel count overflows u32: {width}x{height}")]
    ExtentOverflow { width: u32, height: u32 },
    #[error(
        "color-target byte length overflows u32: {}x{} {format:?}",
        extent.width, extent.height
    )]
    TargetByteLengthOverflow {
        extent: ColorTargetExtent,
        format: ColorTargetFormat,
    },
    #[error("color-target range overflows u32: start={start:#010x} bytes={byte_len:#x}")]
    TargetAddressOverflow { start: u32, byte_len: u32 },
    #[error("color-target rectangle is empty: origin=({x},{y}) extent={width}x{height}")]
    ZeroRectangle {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    #[error("color-target rectangle {axis} coordinate overflows: origin={origin} length={length}")]
    RectangleCoordinateOverflow {
        axis: &'static str,
        origin: u32,
        length: u32,
    },
    #[error(
        "color-target rectangle {rectangle:?} is outside {:?} at {:#010x}",
        key.extent,
        key.address.get()
    )]
    RectangleOutOfBounds {
        key: ColorTargetKey,
        rectangle: TargetRectangle,
    },
    #[error(
        "color-target memory-layout mismatch: registry={registry_bytes:#x} target={target_bytes:#x}"
    )]
    MemoryLayoutMismatch {
        registry_bytes: u32,
        target_bytes: u32,
    },
    #[error("color-target registry capacity is zero")]
    ZeroRegistryCapacity,
    #[error(
        "deferred GPU surface generation mismatch for {key:?}: expected {expected}, resident has {actual}"
    )]
    DeferredSurfaceGenerationMismatch {
        key: ColorTargetKey,
        expected: u64,
        actual: u64,
    },
    #[error(
        "color-target registry is full at {capacity} residents and cannot evict one: {cause}; candidate={candidate:?}"
    )]
    RegistryFull {
        capacity: usize,
        candidate: ColorTargetKey,
        cause: RegistryFullCause,
    },
    #[error(
        "color-target generation exhausted for {key:?} at {}",
        current.get()
    )]
    GenerationExhausted {
        key: ColorTargetKey,
        current: TargetGeneration,
    },
    #[error(
        "color-target completion does not belong to candidate: candidate={candidate_key:?}/{}/{candidate_range:?} completion={plan_key:?}/{}/{plan_range:?}",
        candidate_generation.get(),
        plan_generation.get()
    )]
    InitializationPlanMismatch {
        candidate_key: ColorTargetKey,
        candidate_generation: TargetGeneration,
        plan_key: ColorTargetKey,
        plan_generation: TargetGeneration,
        candidate_range: PhysicalRange,
        plan_range: PhysicalRange,
    },
    #[error(
        "completed color bytes do not belong to target {key:?}/{}: bytes={byte_key:?}/{} expected_format={expected_format:?} actual_format={actual_format:?}",
        generation.get(),
        byte_generation.get()
    )]
    CompletedByteDomainMismatch {
        key: ColorTargetKey,
        generation: TargetGeneration,
        byte_key: ColorTargetKey,
        byte_generation: TargetGeneration,
        expected_format: ColorTargetFormat,
        actual_format: ColorTargetFormat,
    },
    #[error(
        "completed color bytes for {key:?}/{} have length {actual}; exact target requires {expected}",
        generation.get()
    )]
    CompletedByteLengthMismatch {
        key: ColorTargetKey,
        generation: TargetGeneration,
        expected: usize,
        actual: usize,
    },
    #[error(
        "new color target {key:?} cannot become resident from partial initialization {rectangle:?}"
    )]
    PartialNewTargetInitialization {
        key: ColorTargetKey,
        rectangle: TargetRectangle,
    },
    #[error(
        "stale color-target candidate for {key:?}: expected predecessor {expected_predecessor:?}, resident is {actual_resident:?}"
    )]
    StaleCandidateGeneration {
        key: ColorTargetKey,
        expected_predecessor: Option<TargetGeneration>,
        actual_resident: Option<TargetGeneration>,
    },
    #[error(
        "discontinuous task color segment: expected {expected_key:?} after {expected_predecessor:?}, got {actual_key:?} after {actual_predecessor:?}"
    )]
    DiscontinuousTaskColorSegment {
        expected_key: ColorTargetKey,
        actual_key: ColorTargetKey,
        expected_predecessor: Option<TargetGeneration>,
        actual_predecessor: Option<TargetGeneration>,
    },
    #[error(
        "ordered CPU color completion mismatch: expected {expected_key:?}/{} after {expected_predecessor:?}, got {actual_key:?}/{} after {actual_predecessor:?}",
        expected_generation.get(),
        actual_generation.get(),
    )]
    OrderedCpuCandidateMismatch {
        expected_key: ColorTargetKey,
        actual_key: ColorTargetKey,
        expected_generation: TargetGeneration,
        actual_generation: TargetGeneration,
        expected_predecessor: Option<TargetGeneration>,
        actual_predecessor: Option<TargetGeneration>,
    },
    #[error("sparse color checkpoint operation {operation} does not name RDRAM")]
    SparseCheckpointNonRdramWrite { operation: u32 },
    #[error("sparse color checkpoint range {range:?} lies outside target {key:?}")]
    SparseCheckpointRangeOutsideTarget {
        key: ColorTargetKey,
        range: PhysicalRange,
    },
    #[error(
        "sparse color checkpoint payload digest differs from completed write operation {operation}"
    )]
    SparseCheckpointDigestMismatch { operation: u32 },
    #[error("sparse row-bin checkpoint has no journal writes")]
    SparseCheckpointEmpty,
    #[error("sparse color checkpoint has {actual} patches; expected {expected} journal writes")]
    SparseCheckpointPatchCountMismatch { expected: usize, actual: usize },
    #[error("sparse color checkpoint patch {position} names {actual:?}; expected {expected:?}")]
    SparseCheckpointAccessMismatch {
        position: usize,
        expected: fn64_render_ir::ResourceAccess,
        actual: fn64_render_ir::ResourceAccess,
    },
    #[error("sparse row-bin checkpoint range {range:?} is not one aligned row inside {key:?}")]
    SparseCheckpointAccessNotRow {
        key: ColorTargetKey,
        range: PhysicalRange,
    },
    #[error("sparse row-bin checkpoint claims {actual:?}; journal rows derive {expected:?}")]
    SparseCheckpointClaimedRectangleMismatch {
        expected: TargetRectangle,
        actual: TargetRectangle,
    },
    #[error(
        "hidden-coverage publication for {key:?} has {actual} visible bytes; expected {expected}"
    )]
    HiddenCoverageByteLengthMismatch {
        key: ColorTargetKey,
        expected: usize,
        actual: usize,
    },
    #[error("hidden-coverage publication for {key:?} has {actual} cells; expected {expected}")]
    HiddenCoverageCellCountMismatch {
        key: ColorTargetKey,
        expected: usize,
        actual: usize,
    },
    #[error("hidden-coverage publication for {key:?} pixel {index} has invalid count {count}")]
    HiddenCoverageCountInvalid {
        key: ColorTargetKey,
        index: usize,
        count: u8,
    },
    #[error(
        "hidden-coverage publication for {key:?} pixel {index} count {count} requires visible bit {expected}, got {actual}"
    )]
    HiddenCoverageVisibleBitMismatch {
        key: ColorTargetKey,
        index: usize,
        count: u8,
        expected: u8,
        actual: u8,
    },
    #[error(
        "hidden-coverage fragment [{start}, {}) is not an aligned range inside {key:?}",
        start.saturating_add(*len)
    )]
    HiddenCoverageFragmentOutsideTarget {
        key: ColorTargetKey,
        start: usize,
        len: usize,
    },
    #[error(
        "device color buffer length overflows usize: pixels={pixels} bytes_per_pixel={bytes_per_pixel}"
    )]
    PixelBufferLengthOverflow { pixels: usize, bytes_per_pixel: u32 },
    #[error("device color pixel count for {key:?} is {actual}; exact target requires {expected}")]
    PixelCountMismatch {
        key: ColorTargetKey,
        expected: usize,
        actual: usize,
    },
    #[error("device {format:?} byte length {actual} is not a multiple of {required_multiple}")]
    PixelByteLength {
        format: ColorTargetFormat,
        actual: usize,
        required_multiple: usize,
    },
}

impl From<ValidationError> for TargetError {
    fn from(error: ValidationError) -> Self {
        Self::Address(error)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sparse_checkpoint_tests {
    use super::*;
    use fn64_render_ir::{AccessMode, AccessPurpose, OperationId, RdramResource, ResourceAccess};

    /// An image keys the configured height until a draw into it is
    /// scissored taller; the rows then stick, and a zero configured height
    /// stays zero.
    #[test]
    fn colour_image_rows_stick_to_the_image_above_the_configured_height() {
        let layout = PhysicalMemoryLayout::try_new(0x80_0000).unwrap();
        let image = |address: u32, width| {
            ColorImage::from_wire(ImageFormat::Rgba, PixelSize::Bits16, width, layout.address(address).unwrap())
        };
        let mut rows = ColorImageRows::default();
        assert_eq!(rows.rows(image(0x10_0000, 640), 240), 240);
        rows.raise(0x10_0000, 640, 480);
        rows.raise(0x10_0000, 640, 120);
        assert_eq!(rows.rows(image(0x10_0000, 640), 240), 480);
        assert_eq!(rows.rows(image(0x10_0000, 320), 240), 240);
        assert_eq!(rows.rows(image(0x20_0000, 640), 240), 240);
        assert_eq!(rows.rows(image(0x10_0000, 640), 0), 0);
        for index in 0..8 {
            rows.raise(0x30_0000 + index * 0x1000, 64, 300);
        }
        assert_eq!(rows.rows(image(0x10_0000, 640), 240), 240);
    }

    fn row_bin_patch(
        access: ResourceAccess,
        bytes: &[u8],
        coverage: &[u8],
    ) -> raw_triangle::PreparedRawTriangleCheckpointPatch {
        raw_triangle::PreparedRawTriangleCheckpointPatch {
            access,
            bytes: bytes.to_vec(),
            coverage: coverage.to_vec(),
        }
    }

    fn fixture() -> (PhysicalMemoryLayout, ColorTargetKey) {
        let layout = PhysicalMemoryLayout::try_new(0x20_0000).unwrap();
        let key = ColorTargetKey::try_new(
            layout.address(0x400).unwrap(),
            ColorTargetExtent::try_new(8, 2).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        (layout, key)
    }

    fn initialized_with(
        registry: &ColorTargetRegistry,
        key: ColorTargetKey,
        bytes: Vec<u8>,
        rectangle: TargetRectangle,
    ) -> InitializedCandidateColorTarget {
        let candidate = registry.begin_candidate(key).unwrap();
        initialized_candidate(candidate, bytes, rectangle)
    }

    fn initialized_candidate(
        candidate: CandidateColorTarget,
        bytes: Vec<u8>,
        rectangle: TargetRectangle,
    ) -> InitializedCandidateColorTarget {
        let key = candidate.key();
        let generation = candidate.generation();
        let device_bytes =
            DeviceColorBytes::new_for_fill(key, generation, key.format(), bytes).unwrap();
        candidate
            .admit_completed_initialization(CompletedColorTargetWrite::new_for_fill(
                key,
                generation,
                key.range(),
                rectangle,
                device_bytes,
                None,
            ))
            .unwrap()
    }

    fn write(key: ColorTargetKey, operation: u32, start: u32, bytes: &[u8]) -> CompletedWrite {
        let range = key
            .address()
            .layout()
            .range(start, start + bytes.len() as u32)
            .unwrap();
        let access = ResourceAccess::try_new(
            OperationId::new(operation),
            AccessMode::Write,
            AccessPurpose::RenderTarget,
            ResourceRegion::Rdram {
                resource: RdramResource::ColorFramebuffer,
                range,
            },
        )
        .unwrap();
        CompletedWrite::try_from_bytes(access, bytes).unwrap()
    }

    #[test]
    fn first_generation_partial_checkpoint_has_exact_cardinality_and_zero_base() {
        let (layout, key) = fixture();
        let mut registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let mut full = vec![0u8; key.range().len() as usize];
        full[4..8].copy_from_slice(&[1, 2, 3, 4]);
        let initialized = initialized_with(
            &registry,
            key,
            full,
            TargetRectangle::try_new(2, 0, 2, 1).unwrap(),
        );
        let writes = [write(key, 7, key.address().get() + 4, &[1, 2, 3, 4])];
        let checkpoint = initialized.sparse_checkpoint(&writes).unwrap();
        assert_eq!(checkpoint.payloads().len(), writes.len());
        assert_eq!(checkpoint.payloads().next().unwrap(), [1, 2, 3, 4]);
        let first_transport = checkpoint.shared_payloads().next().unwrap();
        let second_transport = checkpoint.shared_payloads().next().unwrap();
        assert!(Arc::ptr_eq(&first_transport, &second_transport));

        let resident = registry.commit_sparse_checkpoint(checkpoint).unwrap();
        assert_eq!(resident.generation(), TargetGeneration::FIRST);
        assert_eq!(
            resident.device_bytes().device_bytes(),
            &[
                0, 0, 0, 0, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0
            ]
        );
    }

    #[test]
    fn sparse_checkpoint_preserves_exact_physical_coverage_counts() {
        let (layout, key) = fixture();
        let mut registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        let mut bytes = Vec::with_capacity(key.range().len() as usize);
        let mut coverage = ColorCoverageState::unknown(key.extent());
        for pixel in 0..key.extent().pixels() as usize {
            let count = (pixel % 8 + 1) as u8;
            let visible_bit = (crate::Coverage::new(count).stored() >> 2) & 1;
            bytes.extend_from_slice(&(0x2468u16 | u16::from(visible_bit)).to_be_bytes());
            coverage.set_exact(pixel, crate::Coverage::new(count));
        }
        let generation = candidate.generation();
        let device =
            DeviceColorBytes::new_for_fill(key, generation, key.format(), bytes.clone()).unwrap();
        let initialized = candidate
            .admit_completed_initialization(CompletedColorTargetWrite::new_for_fill(
                key,
                generation,
                key.range(),
                TargetRectangle::try_new(0, 0, key.extent().width(), key.extent().height()).unwrap(),
                device,
                Some(coverage.clone()),
            ))
            .unwrap();
        let writes = [write(key, 9, key.address().get(), &bytes)];
        let checkpoint = initialized.sparse_checkpoint(&writes).unwrap();
        let resident = registry.commit_sparse_checkpoint(checkpoint).unwrap();
        assert_eq!(resident.coverage(), &coverage);
        assert_eq!(registry.project_coverage(key, &bytes), coverage);
    }

    #[test]
    fn sparse_coverage_uses_one_cell_per_rgba32_pixel_across_unequal_fragments() {
        let (layout, rgba16) = fixture();
        let key =
            ColorTargetKey::try_new(rgba16.address(), rgba16.extent(), ColorTargetFormat::Rgba32)
                .unwrap();
        let mut registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        let base = key.address().get();
        let pair = [1, 2, 3, 0x20, 4, 5, 6, 0x60];
        let single = [7, 8, 9, 0xe0];
        let accesses = [
            write(key, 4, base + 4, &pair).access(),
            write(key, 5, base + 24, &single).access(),
        ];
        let (checkpoint, _) = SparseInitializedColorCheckpoint::from_row_bin_execution(
            &candidate,
            TargetRectangle::try_new(1, 0, 6, 1).unwrap(),
            vec![
                row_bin_patch(accesses[0], &pair, &[2, 4]),
                row_bin_patch(accesses[1], &single, &[8]),
            ],
            &accesses,
        )
        .unwrap();
        let resident = registry.commit_sparse_checkpoint(checkpoint).unwrap();
        assert_eq!(
            resident.coverage().cells(),
            [0, 2, 4, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(resident.coverage().unknown_cells(), 13);
        assert_eq!(&resident.device_bytes().device_bytes()[24..28], &single);
    }

    #[test]
    fn sparse_coverage_snapshot_preserves_overlapping_separated_and_unknown_cells() {
        let (layout, key) = fixture();
        let mut registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let full = vec![0u8; key.range().len() as usize];
        let mut initialized = initialized_with(
            &registry,
            key,
            full,
            TargetRectangle::try_new(0, 0, 8, 2).unwrap(),
        );
        let cells = [2, 0, 4, 1, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0];
        for (index, count) in cells.iter().copied().enumerate() {
            if count != 0 {
                initialized
                    .coverage
                    .set_exact(index, crate::Coverage::new(count));
            }
        }
        let base = key.address().get();
        let writes = [
            write(key, 3, base, &[0; 6]),
            write(key, 1, base + 18, &[0; 4]),
            write(key, 5, base + 2, &[0; 6]),
        ];
        let accesses = writes.map(|write| write.access());
        let snapshot = initialized.sparse_checkpoint(&writes).unwrap();
        let (from_accesses, commitments) = initialized
            .sparse_checkpoint_from_accesses(&accesses)
            .unwrap();
        assert_eq!(commitments, writes);
        assert_eq!(from_accesses, snapshot);
        assert_eq!(snapshot.coverage.as_ref(), [2, 0, 4, 3, 0, 0, 4, 1]);
        initialized.coverage.set_exact(1, crate::Coverage::new(3));
        let resident = registry.commit_sparse_checkpoint(snapshot).unwrap();
        assert_eq!(resident.coverage().cells(), cells);
        assert_eq!(resident.coverage().unknown_cells(), 12);

        let candidate = registry.begin_candidate(key).unwrap();
        let (successor, _) = SparseInitializedColorCheckpoint::from_row_bin_execution(
            &candidate,
            TargetRectangle::try_new(0, 0, 4, 2).unwrap(),
            vec![
                row_bin_patch(accesses[0], &[0; 6], &[3, 4, 1]),
                row_bin_patch(accesses[1], &[0; 4], &[0, 2]),
                row_bin_patch(accesses[2], &[0; 6], &[0, 2, 4]),
            ],
            &accesses,
        )
        .unwrap();
        assert_eq!(successor.coverage.as_ref(), [3, 4, 1, 0, 2, 0, 2, 4]);
        let resident = registry.commit_sparse_checkpoint(successor).unwrap();
        assert_eq!(
            resident.coverage().cells(),
            [3, 0, 2, 4, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0]
        );
        assert_eq!(resident.coverage().unknown_cells(), 12);
    }

    #[test]
    fn row_bin_checkpoint_sealer_preserves_journal_order_payloads_and_coverage() {
        let (layout, key) = fixture();
        let registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        let first = write(key, 9, key.address().get(), &[0x24, 0x68, 0x24, 0x68]);
        let second = write(key, 3, key.address().get() + 8, &[0x13, 0x56, 0x13, 0x56]);
        let (checkpoint, writes) = SparseInitializedColorCheckpoint::from_row_bin_execution(
            &candidate,
            TargetRectangle::try_new(0, 0, 6, 1).unwrap(),
            vec![
                row_bin_patch(first.access(), &[0x24, 0x68, 0x24, 0x68], &[1, 1]),
                row_bin_patch(second.access(), &[0x13, 0x56, 0x13, 0x56], &[1, 1]),
            ],
            &[first.access(), second.access()],
        )
        .unwrap();
        assert_eq!(
            writes
                .iter()
                .map(|write| write.access().operation().get())
                .collect::<Vec<_>>(),
            [9, 3]
        );
        assert_eq!(
            checkpoint.payloads().collect::<Vec<_>>(),
            [&[0x24, 0x68, 0x24, 0x68][..], &[0x13, 0x56, 0x13, 0x56][..]]
        );
    }

    #[test]
    fn row_bin_checkpoint_sealer_rejects_cardinality_order_and_target_forgery() {
        let (layout, key) = fixture();
        let registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        let first = write(key, 9, key.address().get(), &[0x24, 0x68, 0x24, 0x68]);
        let second = write(key, 3, key.address().get() + 8, &[0x13, 0x56, 0x13, 0x56]);
        let full = TargetRectangle::try_new(0, 0, 8, 2).unwrap();

        assert!(matches!(
            SparseInitializedColorCheckpoint::from_row_bin_execution(
                &candidate,
                full,
                vec![row_bin_patch(
                    first.access(),
                    &[0x24, 0x68, 0x24, 0x68],
                    &[1, 1]
                )],
                &[first.access(), second.access()],
            ),
            Err(TargetError::SparseCheckpointPatchCountMismatch {
                expected: 2,
                actual: 1
            })
        ));
        assert!(matches!(
            SparseInitializedColorCheckpoint::from_row_bin_execution(
                &candidate,
                full,
                vec![
                    row_bin_patch(second.access(), &[0x13, 0x56, 0x13, 0x56], &[1, 1]),
                    row_bin_patch(first.access(), &[0x24, 0x68, 0x24, 0x68], &[1, 1]),
                ],
                &[first.access(), second.access()],
            ),
            Err(TargetError::SparseCheckpointAccessMismatch { position: 0, .. })
        ));
        assert!(matches!(
            SparseInitializedColorCheckpoint::from_row_bin_execution(
                &candidate,
                full,
                vec![row_bin_patch(
                    first.access(),
                    &[0x24, 0x68, 0x24, 0x68],
                    &[1, 1]
                )],
                &[first.access()],
            ),
            Err(TargetError::SparseCheckpointClaimedRectangleMismatch { .. })
        ));
        assert!(matches!(
            SparseInitializedColorCheckpoint::from_row_bin_execution(
                &candidate,
                full,
                Vec::new(),
                &[],
            ),
            Err(TargetError::SparseCheckpointEmpty)
        ));
        assert!(matches!(
            SparseInitializedColorCheckpoint::from_row_bin_execution(
                &candidate,
                TargetRectangle::try_new(7, 1, 2, 1).unwrap(),
                vec![row_bin_patch(
                    first.access(),
                    &[0x24, 0x68, 0x24, 0x68],
                    &[1, 1]
                )],
                &[first.access()],
            ),
            Err(TargetError::RectangleOutOfBounds { .. })
        ));
        assert!(registry.residents().is_empty());
    }

    #[test]
    fn row_bin_checkpoint_sealer_rejects_bad_payload_and_hidden_coverage() {
        let (layout, key) = fixture();
        let mut registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        let declared = write(key, 9, key.address().get(), &[0x24, 0x68, 0x24, 0x68]);
        let claimed = TargetRectangle::try_new(0, 0, 2, 1).unwrap();

        assert!(SparseInitializedColorCheckpoint::from_row_bin_execution(
            &candidate,
            claimed,
            vec![row_bin_patch(declared.access(), &[0x24, 0x68], &[1])],
            &[declared.access()],
        )
        .is_err());
        assert!(matches!(
            SparseInitializedColorCheckpoint::from_row_bin_execution(
                &candidate,
                claimed,
                vec![row_bin_patch(
                    declared.access(),
                    &[0x24, 0x68, 0x24, 0x68],
                    &[1]
                )],
                &[declared.access()],
            ),
            Err(TargetError::HiddenCoverageCellCountMismatch { .. })
        ));
        assert!(matches!(
            SparseInitializedColorCheckpoint::from_row_bin_execution(
                &candidate,
                claimed,
                vec![row_bin_patch(
                    declared.access(),
                    &[0x24, 0x68, 0x24, 0x68],
                    &[9, 1]
                )],
                &[declared.access()],
            ),
            Err(TargetError::HiddenCoverageCountInvalid { index: 0, .. })
        ));
        assert!(matches!(
            SparseInitializedColorCheckpoint::from_row_bin_execution(
                &candidate,
                claimed,
                vec![row_bin_patch(
                    declared.access(),
                    &[0x24, 0x68, 0x24, 0x68],
                    &[8, 1]
                )],
                &[declared.access()],
            ),
            Err(TargetError::HiddenCoverageVisibleBitMismatch { index: 0, .. })
        ));

        let (unknown, _) = SparseInitializedColorCheckpoint::from_row_bin_execution(
            &candidate,
            claimed,
            vec![row_bin_patch(
                declared.access(),
                &[0x24, 0x68, 0x24, 0x68],
                &[0, 1],
            )],
            &[declared.access()],
        )
        .unwrap();
        let resident = registry.commit_sparse_checkpoint(unknown).unwrap();
        assert_eq!(resident.coverage().exact(0), None);
        assert_eq!(resident.coverage().exact(1), Some(crate::Coverage::new(1)));
    }

    #[test]
    fn overlapping_packet_checkpoints_preserve_intermediate_and_final_generations() {
        let (layout, key) = fixture();
        let mut registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let first_bytes = vec![0x11; key.range().len() as usize];
        let first = initialized_with(
            &registry,
            key,
            first_bytes.clone(),
            TargetRectangle::try_new(0, 0, 8, 2).unwrap(),
        );
        let first_writes = [write(key, 0, key.address().get(), &first_bytes)];
        let first_checkpoint = first.sparse_checkpoint(&first_writes).unwrap();
        registry.commit_sparse_checkpoint(first_checkpoint).unwrap();
        assert_eq!(
            registry.residents()[0].device_bytes().device_bytes(),
            first_bytes
        );

        let mut second_bytes = first_bytes;
        second_bytes[8..16].fill(0x22);
        let second = initialized_with(
            &registry,
            key,
            second_bytes.clone(),
            TargetRectangle::try_new(4, 0, 4, 1).unwrap(),
        );
        let second_writes = [write(key, 1, key.address().get() + 8, &second_bytes[8..16])];
        let second_checkpoint = second.sparse_checkpoint(&second_writes).unwrap();
        let resident = registry
            .commit_sparse_checkpoint(second_checkpoint)
            .unwrap();
        assert_eq!(resident.generation().get(), 2);
        assert_eq!(resident.device_bytes().device_bytes(), second_bytes);
    }

    #[test]
    fn stale_sparse_checkpoint_rejection_is_failure_atomic() {
        let (layout, key) = fixture();
        let mut registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        registry
            .commit_initialized(initialized_with(
                &registry,
                key,
                vec![0x10; key.range().len() as usize],
                TargetRectangle::try_new(0, 0, 8, 2).unwrap(),
            ))
            .unwrap();
        let make_checkpoint = |registry: &ColorTargetRegistry, value: u8| {
            let bytes = vec![value; key.range().len() as usize];
            let initialized = initialized_with(
                registry,
                key,
                bytes.clone(),
                TargetRectangle::try_new(0, 0, 8, 2).unwrap(),
            );
            initialized
                .sparse_checkpoint(&[write(key, 2, key.address().get(), &bytes)])
                .unwrap()
        };
        let accepted = make_checkpoint(&registry, 0x20);
        let stale = make_checkpoint(&registry, 0x30);
        registry.commit_sparse_checkpoint(accepted).unwrap();
        let before = registry.residents()[0].clone();
        assert!(matches!(
            registry.commit_sparse_checkpoint(stale),
            Err(TargetError::StaleCandidateGeneration { .. })
        ));
        assert_eq!(registry.residents()[0], before);
    }

    #[test]
    fn owned_task_shadow_moves_the_full_accumulator_allocation() {
        let (layout, key) = fixture();
        let mut registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let initialized = initialized_with(
            &registry,
            key,
            vec![0x55; key.range().len() as usize],
            TargetRectangle::try_new(0, 0, 8, 2).unwrap(),
        );
        let allocation = initialized.device_bytes().device_bytes().as_ptr();
        let reservation = OrderedCpuCandidateReservation::new(&initialized.candidate);
        let continuity = OrderedCpuColorContinuity::start(reservation, &initialized, &[]).unwrap();
        let before = registry.residents().to_vec();
        let prepared = registry
            .prepare_owned_task_shadow_install(continuity.finish(initialized).unwrap())
            .unwrap();
        assert_eq!(registry.residents(), before);
        let resident = registry.install_prepared_owned_task_shadow(prepared);
        assert_eq!(resident.device_bytes().device_bytes().as_ptr(), allocation);
    }

    #[test]
    fn ordered_cpu_reservation_rejects_candidate_substitution_and_generation_skip() {
        let (layout, key) = fixture();
        let registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let mut planner = ColorTargetExecutionBatch::new();
        let (first_candidate, _) = planner.begin_candidate(&registry, key).unwrap();
        let first_reservation = OrderedCpuCandidateReservation::new(&first_candidate);
        let full = TargetRectangle::try_new(0, 0, 8, 2).unwrap();
        let first = initialized_candidate(
            first_candidate,
            vec![0x11; key.range().len() as usize],
            full,
        );

        let other_key =
            ColorTargetKey::try_new(layout.address(0x800).unwrap(), key.extent(), key.format())
                .unwrap();
        let other_candidate = registry.begin_candidate(other_key).unwrap();
        let other = initialized_candidate(
            other_candidate,
            vec![0x22; other_key.range().len() as usize],
            full,
        );
        assert!(matches!(
            first_reservation.validate(&other),
            Err(TargetError::OrderedCpuCandidateMismatch { .. })
        ));

        let continuity = OrderedCpuColorContinuity::start(first_reservation, &first, &[]).unwrap();
        let (_second_candidate, _) = planner.begin_candidate(&registry, key).unwrap();
        let (third_candidate, _) = planner.begin_candidate(&registry, key).unwrap();
        let third_reservation = OrderedCpuCandidateReservation::new(&third_candidate);
        let third = initialized_candidate(
            third_candidate,
            vec![0x33; key.range().len() as usize],
            full,
        );
        assert!(matches!(
            continuity.append(third_reservation, &third, &[]),
            Err(TargetError::DiscontinuousTaskColorSegment { .. })
        ));
    }

    #[test]
    fn sparse_checkpoint_rejects_digest_mutation_and_binds_operation_order() {
        let (layout, key) = fixture();
        let registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let mut bytes = vec![0u8; key.range().len() as usize];
        bytes[0..4].copy_from_slice(&[1, 2, 3, 4]);
        bytes[8..12].copy_from_slice(&[5, 6, 7, 8]);
        let initialized = initialized_with(
            &registry,
            key,
            bytes,
            TargetRectangle::try_new(0, 0, 8, 2).unwrap(),
        );
        let first = write(key, 9, key.address().get(), &[1, 2, 3, 4]);
        let second = write(key, 3, key.address().get() + 8, &[5, 6, 7, 8]);
        let checkpoint = initialized.sparse_checkpoint(&[second, first]).unwrap();
        assert_eq!(
            checkpoint
                .writes()
                .map(|write| write.access().operation().get())
                .collect::<Vec<_>>(),
            [3, 9],
            "checkpoint order is the supplied journal order, never range order"
        );

        let bad_digest = write(key, 9, key.address().get(), &[9, 9, 9, 9]);
        assert!(matches!(
            initialized.sparse_checkpoint(&[bad_digest]),
            Err(TargetError::SparseCheckpointDigestMismatch { operation: 9 })
        ));
    }

    #[test]
    fn access_fused_sparse_checkpoint_matches_independent_write_validation() {
        let (layout, key) = fixture();
        let registry = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let mut bytes = vec![0u8; key.range().len() as usize];
        bytes[0..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        bytes[4..12].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
        let initialized = initialized_with(
            &registry,
            key,
            bytes,
            TargetRectangle::try_new(0, 0, 6, 1).unwrap(),
        );
        let first = write(
            key,
            7,
            key.address().get(),
            initialized.device_bytes().device_bytes().get(0..8).unwrap(),
        );
        let second = write(
            key,
            8,
            key.address().get() + 4,
            initialized
                .device_bytes()
                .device_bytes()
                .get(4..12)
                .unwrap(),
        );
        let expected = initialized.sparse_checkpoint(&[second, first]).unwrap();
        let (actual, writes) = initialized
            .sparse_checkpoint_from_accesses(&[second.access(), first.access()])
            .unwrap();
        assert_eq!(writes, [second, first]);
        assert_eq!(actual, expected);
    }

    #[test]
    fn admit_sparse_strip_checkpoint_matches_full_target_commit() {
        use crate::Coverage;

        let layout = PhysicalMemoryLayout::try_new(0x20_0000).unwrap();
        let key = ColorTargetKey::try_new(
            layout.address(0x400).unwrap(),
            ColorTargetExtent::try_new(8, 4).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let row_bytes = (key.extent().width() * key.format().bytes_per_pixel()) as usize;
        let total_bytes = key.range().len() as usize;
        let mut initial = vec![0u8; total_bytes];
        for (idx, chunk) in initial.chunks_exact_mut(2).enumerate() {
            let v = ((idx as u16).wrapping_mul(37) << 1) | 1;
            chunk.copy_from_slice(&v.to_be_bytes());
        }

        let mut reg_full = ColorTargetRegistry::try_new(layout, 2).unwrap();
        let mut reg_strip = ColorTargetRegistry::try_new(layout, 2).unwrap();

        let seed_rect =
            TargetRectangle::try_new(0, 0, key.extent().width(), key.extent().height()).unwrap();
        let init_full = initialized_with(&reg_full, key, initial.clone(), seed_rect);
        let init_strip = initialized_with(&reg_strip, key, initial.clone(), seed_rect);
        reg_full.commit_initialized(init_full).unwrap();
        reg_strip.commit_initialized(init_strip).unwrap();

        // Patch rows 1..3 (a 2-row strip inside the 4-row target) with distinct RGBA16 + coverage.
        let strip_y0 = 1u32;
        let strip_y1 = 3u32;
        let mut full_next = initial.clone();
        let mut full_cov = reg_full
            .residents()
            .iter()
            .find(|r| r.key() == key)
            .unwrap()
            .coverage()
            .clone();
        full_cov.reconcile_unknown_visible(key, &initial);
        let mut strip_bytes =
            initial[(strip_y0 as usize * row_bytes)..(strip_y1 as usize * row_bytes)].to_vec();
        let mut strip_cov =
            Vec::with_capacity((strip_y1 - strip_y0) as usize * key.extent().width() as usize);
        for row in strip_y0..strip_y1 {
            for col in 0..key.extent().width() {
                let pixel_idx = (row * key.extent().width() + col) as usize;
                let existing = full_cov.exact(pixel_idx).unwrap();
                strip_cov.push(existing.count());
            }
        }
        let patch_x0 = 2u32;
        let patch_w = 4u32;
        for row in strip_y0..strip_y1 {
            for col in patch_x0..(patch_x0 + patch_w) {
                let cov_stored = ((row + col) % 8) as u8;
                let cov = Coverage::from_stored(cov_stored);
                let pixel = (0x8000u16 | ((row as u16) << 6) | ((col as u16) << 1))
                    | u16::from((cov_stored >> 2) & 1);
                let full_off = (row as usize) * row_bytes + (col as usize) * 2;
                let strip_off = ((row - strip_y0) as usize) * row_bytes + (col as usize) * 2;
                full_next[full_off..full_off + 2].copy_from_slice(&pixel.to_be_bytes());
                strip_bytes[strip_off..strip_off + 2].copy_from_slice(&pixel.to_be_bytes());
                full_cov.set_exact((row * key.extent().width() + col) as usize, cov);
                strip_cov[((row - strip_y0) * key.extent().width() + col) as usize] = cov.count();
            }
        }

        let accesses: Vec<ResourceAccess> = (strip_y0..strip_y1)
            .enumerate()
            .map(|(op, row)| {
                let addr = key.address().get() + row * row_bytes as u32 + patch_x0 * 2;
                let off = (row as usize) * row_bytes + (patch_x0 as usize) * 2;
                write(
                    key,
                    op as u32 + 1,
                    addr,
                    &full_next[off..off + (patch_w as usize) * 2],
                )
                .access()
            })
            .collect();
        let rect =
            TargetRectangle::try_new(patch_x0, strip_y0, patch_w, strip_y1 - strip_y0).unwrap();

        let cand_full = reg_full.begin_candidate(key).unwrap();
        let gen_full = cand_full.generation();
        let device_full =
            DeviceColorBytes::new_for_fill(key, gen_full, key.format(), full_next).unwrap();
        let committed_full = cand_full
            .admit_completed_initialization(CompletedColorTargetWrite::new_for_fill(
                key,
                gen_full,
                key.range(),
                rect,
                device_full,
                Some(full_cov),
            ))
            .unwrap();
        let (expected_ckpt, expected_writes) = committed_full
            .sparse_checkpoint_from_accesses(&accesses)
            .unwrap();
        reg_full.commit_sparse_checkpoint(expected_ckpt).unwrap();

        let cand_strip = reg_strip.begin_candidate(key).unwrap();
        let (actual_ckpt, actual_writes) = cand_strip
            .admit_sparse_strip_checkpoint(
                rect,
                strip_y0,
                &strip_bytes,
                &strip_cov,
                &accesses,
            )
            .unwrap();
        reg_strip.commit_sparse_checkpoint(actual_ckpt).unwrap();

        assert_eq!(actual_writes, expected_writes);
        let res_strip = reg_strip
            .residents()
            .iter()
            .find(|r| r.key() == key)
            .unwrap();
        let res_full = reg_full
            .residents()
            .iter()
            .find(|r| r.key() == key)
            .unwrap();
        assert_eq!(
            res_strip.device_bytes().device_bytes(),
            res_full.device_bytes().device_bytes()
        );
        assert_eq!(res_strip.coverage(), res_full.coverage());
        assert_eq!(reg_strip.hidden_coverage(), reg_full.hidden_coverage());
    }
}

//! Guest-RDRAM VI scanout for [`crate::WgpuBackend::present`].
//!
//! ## What this is, and what it deliberately is not
//!
//! One hardware VI retrace selects a rectangle of guest RDRAM through the
//! latched fourteen-word register image and emits it as a field. That is the
//! whole of what this module does: it reads the programmed source rectangle
//! out of physical RDRAM, expands it to 8-bit RGBA, and maps output pixels to
//! source samples. It performs **no rasterization** -- the pixels it presents
//! were already written to guest memory by whatever produced them (for the
//! raw-DPC lane, an admitted `FillRectangle` copied back by
//! `fn64-abi`'s `copy_committed_guest_writes`).
//!
//! Every VI filter this module does *not* implement is a **named, specific**
//! refusal naming the filter, never a generic "out of scope" and never a
//! silent pass-through. See [`ViScanoutRefusal`].
//!
//! ## Coordinate convention: fn64's, stated explicitly
//!
//! RT64 computes `xScaleFloat() = 1024.0f / xScale` and *divides* by it.
//! fn64 keeps the raw U2.10 register field and *multiplies*:
//!
//! ```text
//! position_u2_10 = offset_u2_10 + output_index * step_u2_10
//! source_index   = position_u2_10 >> 10
//! ```
//!
//! The two disagree on 1,247 pairs, all exact half-integer ties, with RT64
//! always rounding down (`docs/rt64/RT64-PORT-PARITY.md`'s VI scale row). **This
//! module follows fn64's convention**, which is the live one -- the same
//! integer arithmetic `fn64-render-reference`'s `AxisPositionU10Fraction`
//! (`crates/fn64-render-reference/src/vi.rs:353-375`) already uses. RT64's
//! reciprocal is deliberately not imported; doing so silently would change
//! the sampled column on every tie.
//!
//! ## Byte-lane authority
//!
//! Source pixels are read through [`fn64_runtime::PhysicalRdramRead`], whose
//! `read_u16`/`read_u8` apply the N64Recomp `^2`/`^3` native-word lane
//! mapping (`crates/fn64-runtime/src/rdram.rs:97-140`). That is the same
//! authority `fn64-render-reference`'s `load_vi_source` reads through, and
//! the same one `RdramViewMut::write_u16` writes through. This module does
//! not index raw bytes, precisely so it cannot invent a second convention.
//!
//! ## Provenance
//!
//! Register field extents are cross-checked against
//! [`crate::rt64_vi_registers`]'s ported `rt64_vi.h` bitfield unions; the
//! decoded semantics come from `fn64_render`'s shared `ViScanoutRegisters`.
//! The public libultra VI interface and the *N64 Programming Manual*'s Video
//! Interface chapter name the registers; US 6,166,748 Figures 35M/35N
//! establish the U2.10 scale/offset split.

use crate::targets::RdramHiddenCoverage;
use fn64_render::{
    vi_public_filters::{
        gamma_dither_quantize_bounded_v1, reference_noise_bit_v1,
        restore_rgba16_component_bounded_v1, restore_rgba16_rgb5_bounded_v1,
        restore_rgba16_rgb_bounded_v1, restore_rgba16_rgba8_interior_bounded_v1, Rgba16Rgb5,
    },
    RenderError, ViFilterControl, ViPixelType, ViPresentation, ViScaleAxis, ViScanoutRegisters,
};
use rayon::prelude::*;
use std::sync::OnceLock;

pub(crate) mod gpu;
pub(crate) mod pass;
pub(crate) use pass::{
    CpuFramebufferSlice, CpuViScanoutPass, PresentTarget, ViDeblurMode, ViFilterConfig,
    ViScanoutPass, ViScanoutRequest, ViScanoutSource,
};

/// A VI feature this scanout genuinely does not implement, named
/// individually so a rejection says *which* filter was programmed rather
/// than that presentation "is out of scope".
///
/// Every variant is a real refusal: reaching one means the guest programmed
/// a filter whose output this module cannot produce, and producing the
/// unfiltered image anyway would be a silent wrong answer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum ViScanoutRefusal {
    /// VI STATUS bit 16 **with a coverage-bearing pixel that this backend
    /// cannot classify**: dither restoration is implemented (see
    /// [`restore_dither`]), but only for RGBA16. Bit 16 over an RGBA32
    /// scanout image asks to restore a five-bit dither that an eight-bit
    /// source never carried, which the reference backend also refuses
    /// (`crates/fn64-render-reference/src/vi.rs`'s "VI dither restoration
    /// requires an RGBA16 scanout image").
    DitherRestorationNonRgba16,
    /// `osViFade`'s two-row interpolation.
    Fade,
    /// `osViRepeatLine`.
    RepeatLine,
    /// VI STATUS pixel type 1.
    ReservedPixelType,
}

impl ViScanoutRefusal {
    /// The exact reason text carried into `RenderError::Backend`.
    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::DitherRestorationNonRgba16 => {
                "VI STATUS bit 16 selects the dither-restoration filter over a non-RGBA16 \
                 scanout image; there is no five-bit dither in an RGBA32 source to restore"
            }
            Self::Fade => {
                "osViFade programmed a two-row interpolation factor; this scanout implements \
                 no fade"
            }
            Self::RepeatLine => {
                "osViRepeatLine is programmed; this scanout implements no repeat-line"
            }
            Self::ReservedPixelType => "VI STATUS selects reserved pixel type 1",
        }
    }

    pub(crate) fn into_error(self) -> RenderError {
        RenderError::Backend {
            backend: "render-wgpu-vi-scanout",
            reason: self.reason().to_string(),
        }
    }
}

/// One presented VI field: 8-bit RGBA at exactly the guest-programmed active
/// output rectangle.
///
/// `width`/`height` are `ViActiveWindow::output_width`/`output_height` --
/// the guest's own digital output rectangle, never a host window size and
/// never the source image's extent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresentedField {
    /// Guest-programmed active output width in pixels.
    pub width: u32,
    /// Guest-programmed active output lines for this exact field.
    pub height: u32,
    /// Row-major, tightly packed, four bytes per pixel, R G B A.
    pub rgba8: Vec<u8>,
    /// The exact VI image that selected this field, retained so a consumer
    /// cannot pair a field with a different retrace's registers.
    pub presentation: ViPresentation,
}

impl PresentedField {
    /// The pixel at `(x, y)` as `[r, g, b, a]`, or `None` outside the field.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let start = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        Some([
            self.rgba8[start],
            self.rgba8[start + 1],
            self.rgba8[start + 2],
            self.rgba8[start + 3],
        ])
    }
}

/// Guest memory footprint one field reads, derived from the live registers.
///
/// Kept as its own value so the bounds check happens once, against the whole
/// rectangle, before a single pixel is read -- rather than relying on each
/// per-pixel read's own panic.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct SourceGeometry {
    origin: u32,
    stride_pixels: u32,
    /// Source rows the programmed vertical coordinates actually reach.
    rows: u64,
    bytes_per_pixel: u8,
    pixel_type: ViPixelType,
}

/// The five-bit-to-eight-bit channel expansion the VI performs on RGBA16.
///
/// Replicating the top three bits into the low three is the standard public
/// expansion and is exactly `fn64-render-reference`'s `expand_five_bit`
/// (`crates/fn64-render-reference/src/vi.rs:206-209`). Its inverse
/// (`>> 3`) recovers the original five bits for every input, which is what
/// lets a hand-derived RGBA16 expectation be compared either way.
const fn expand_five_bit(value: u8) -> u8 {
    (value << 3) | (value >> 2)
}

/// fn64's U2.10 source coordinate: multiply the raw register step, never
/// divide by a reciprocal. See this module's header for the RT64
/// disagreement this deliberately does not adopt.
///
/// Superseded at the sampling sites by [`AxisSample::from_output`], which
/// resolves the same position into a lower/upper pair so bilinear
/// resampling can weight between them. Retained as the independent
/// derivation of the *nearest* index: `AxisSample::from_output(..).lower`
/// must equal this for every input, and
/// `replication_agrees_with_source_index_on_every_output_column` pins that
/// so the two cannot drift apart.
#[cfg(test)]
fn source_index(output_index: u32, axis: ViScaleAxis, source_extent: u64) -> u64 {
    let position = u64::from(axis.offset_u2_10())
        .checked_add(
            u64::from(output_index)
                .checked_mul(u64::from(axis.step_u2_10()))
                .expect("VI source coordinate product overflow"),
        )
        .expect("VI source coordinate sum overflow");
    let index = position >> ViScaleAxis::FRACTION_BITS;
    // The high edge is held, matching the reference backend's `HeldLast`
    // bound (`crates/fn64-render-reference/src/vi.rs:403-409`). A source
    // extent is never zero here: `SourceGeometry` proves both axes nonzero
    // before any sampling runs.
    index.min(source_extent - 1)
}

/// Rows of source the programmed vertical coordinates actually touch,
/// **plus exactly the halo the enabled filters read past them**, so the
/// footprint check covers what will be read and nothing more.
///
/// Three terms, each derived from a specific reader:
///
/// - `last_center + 1` -- the coordinate generator itself. The last output
///   row maps to source row `last_center`, and rows are counted from zero.
/// - `+ 1` when resampling is enabled ([`resample_bilinear`]) -- bilinear
///   interpolation reads `AxisSample::lower` **and** `upper = lower + 1`, so
///   the row below the last centre is a real read. Without this term the
///   last output row silently degrades to `HeldLast` and stops
///   interpolating, which is a wrong image rather than a refused one.
/// - `+ 1` when dither restoration is enabled ([`SourcePlane::restore_dither`])
///   -- its 3x3 neighbourhood reads one row below each restored pixel.
///
/// The two halos are `max`'d rather than summed: both name the single row
/// immediately below the last centre, and neither reads further.
///
/// This is the same decomposition `fn64-render-reference`'s
/// `vi_source_geometry_with_bottom_halo` performs
/// (`crates/fn64-render-reference/src/backend/vi_source.rs:86-104`), reached
/// here from the readers rather than transcribed: a differential against
/// that backend is what exposed the missing terms, on the last output row
/// only, which is exactly where a missing bottom halo shows.
fn source_rows(registers: ViScanoutRegisters, output_height: u32, filters: ViFilterControl) -> u64 {
    let resample = registers.resample();
    let last_output = u64::from(output_height - 1);
    let last = u64::from(resample.y.offset_u2_10())
        .checked_add(
            last_output
                .checked_mul(u64::from(resample.y.step_u2_10()))
                .expect("VI vertical coordinate product overflow"),
        )
        .expect("VI vertical coordinate sum overflow");
    let last_center = last >> ViScaleAxis::FRACTION_BITS;
    let resample_extra = u64::from(filters.antialias_mode.resampling_enabled());
    let restoration_halo =
        u64::from(filters.dither_filter && filters.pixel_type == ViPixelType::Rgba16);
    last_center
        .checked_add(resample_extra.max(restoration_halo))
        .and_then(|value| value.checked_add(1))
        .expect("VI source row count overflow")
}

/// Reject every filter this scanout does not implement, by name, before any
/// memory is read.
///
/// Ordering is deliberate: the reserved pixel type is checked first because
/// it is a malformed register image rather than an unimplemented filter, and
/// `ViPixelType::Reserved` has no byte width to bound-check against.
///
/// A **blanked** field is then admitted unconditionally, before any filter
/// test. This is not a fallback that masks a refusal -- it is the ordering
/// the filters' own domain requires. Every remaining refusal names a filter
/// that transforms *scanned-out pixels*: silhouette AA and dither
/// restoration read per-pixel coverage, divot medians three post-filter
/// samples, resampling interpolates between adjacent source samples, and
/// gamma maps sampled components. A blanked field scans out no source at
/// all -- `SourceGeometry::derive` returns `Ok(None)` for it and the field
/// is black at the programmed rectangle -- so there are no pixels for any
/// of those filters to transform, and no output this module could get
/// wrong. Refusing here would report an unimplemented filter for a field
/// whose contents that filter cannot influence.
///
/// This mirrors `fn64-render-reference`'s `scanout`
/// (`crates/fn64-render-reference/src/vi.rs:37-44`), which likewise returns
/// the cleared field on `blanked || pixel_type == Blank` *before* consulting
/// `silhouette_aa_enabled`, `dither_filter`, `divot`, or `gamma`. The two
/// backends agree on a blanked field precisely because both order it this
/// way; measured on the real WM2000 ROM, its first present latches
/// `AaResampleAlways` **with `ViPixelType::Blank`**, which the reference
/// blanks and this module previously refused.
///
/// **Measured on the real WM2000 ROM, `FN64_RENDER=wgpu`.** Fields 0-19 are
/// blanked; field 20 is the first with content and latches
/// `status=0x00013202`: `ViPixelType::Rgba16`, `ViAaMode::ResampleOnly`
/// (AA mode 2), `dither_filter = true`, and `gamma`, `gamma_dither`,
/// `divot`, `fade`, `repeat_line` all clear. Exactly two of the eight named
/// refusals were reachable, and both are now implemented: dither
/// restoration ([`restore_dither`]) and resampling ([`resample_bilinear`]).
/// Silhouette AA (AA modes 0/1) and divot (bit 4) are now implemented using
/// the physical `RdramHiddenCoverage` sidecar published by `ColorTargetRegistry`
/// alongside the visible RGBA16 low bit. Gamma, fade, and repeat-line stay
/// refusing by name.
fn admitted_filters(vi: ViPresentation) -> Result<(), ViScanoutRefusal> {
    let filters = vi.scanout.filters();
    if filters.pixel_type == ViPixelType::Reserved {
        return Err(ViScanoutRefusal::ReservedPixelType);
    }
    if vi.source_blanked() || filters.pixel_type == ViPixelType::Blank {
        return Ok(());
    }
    if vi.fade.is_some() {
        return Err(ViScanoutRefusal::Fade);
    }
    if vi.repeat_line {
        return Err(ViScanoutRefusal::RepeatLine);
    }
    // VI STATUS bit 16 (dither restoration) applies only to 5-bit-per-channel
    // RGBA16 sources; on RGBA32 hardware treats bit 16 as a no-op because
    // there is no five-bit dither to restore (`ViFilterConfig::from_presentation`
    // maps it to `ViDitherRestore::Disabled` for RGBA32).
    Ok(())
}

impl SourceGeometry {
    /// Derive the read footprint, or report that this field reads no source
    /// at all (`Ok(None)`: a blanked or inactive-window field).
    fn derive(
        vi: ViPresentation,
        registers: ViScanoutRegisters,
    ) -> Result<Option<(Self, u32, u32)>, RenderError> {
        let filters = vi.scanout.filters();
        let Some(window) = registers.active_window() else {
            return Ok(None);
        };
        if vi.source_blanked() || filters.pixel_type == ViPixelType::Blank {
            return Ok(None);
        }
        let (bytes_per_pixel, pixel_type) = match filters.pixel_type {
            ViPixelType::Rgba16 => (2u8, ViPixelType::Rgba16),
            ViPixelType::Rgba32 => (4u8, ViPixelType::Rgba32),
            // `admitted_filters` rejected `Reserved`; `Blank` returned above;
            // `Unspecified` cannot come from a register image, whose
            // `ViFilterControl::from_status` always names one of the four.
            ViPixelType::Blank | ViPixelType::Reserved | ViPixelType::Unspecified => {
                return Err(RenderError::Backend {
                    backend: "render-wgpu-vi-scanout",
                    reason: format!(
                        "VI STATUS decoded to {:?}, which no live register image produces",
                        filters.pixel_type
                    ),
                })
            }
        };
        let output_width = window.output_width();
        let output_height = window.output_height();
        if output_width == 0 || output_height == 0 {
            // `ViActiveWindow::from_registers` proves both intervals
            // nonempty, so a zero output extent cannot be reached from a
            // constructed window. Reject by name rather than dividing by it.
            return Err(RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!(
                    "VI active window has a zero output extent {output_width}x{output_height}"
                ),
            });
        }
        let stride_pixels = registers.width();
        let origin = registers.origin();
        if bytes_per_pixel == 2 && !origin.is_multiple_of(2) {
            return Err(RenderError::InvalidViSourceAlignment {
                origin,
                bytes_per_pixel,
            });
        }
        if bytes_per_pixel == 4 && !origin.is_multiple_of(4) {
            return Err(RenderError::InvalidViSourceAlignment {
                origin,
                bytes_per_pixel,
            });
        }
        Ok(Some((
            Self {
                origin,
                stride_pixels,
                rows: source_rows(registers, output_height, filters),
                bytes_per_pixel,
                pixel_type,
            },
            output_width,
            output_height,
        )))
    }

    fn bounded(mut self, rdram_len: usize, filters: ViFilterControl) -> Result<Self, RenderError> {
        let halo = u64::from(
            filters.antialias_mode.resampling_enabled()
                || (filters.dither_filter && filters.pixel_type == ViPixelType::Rgba16),
        );
        self.rows = fn64_render::ViSourceFootprint {
            origin: self.origin,
            stride_pixels: self.stride_pixels,
            rows: self.rows,
            bytes_per_pixel: self.bytes_per_pixel,
        }
        .fit_filter_rows(rdram_len, self.rows - halo)?
        .rows;
        Ok(self)
    }

    /// Coverage count in `1..=8` for one source pixel.
    ///
    /// For RGBA16, when a physical `RdramHiddenCoverage` sidecar is supplied,
    /// reads the full 3-bit coverage (visible low bit + two hidden bits, with
    /// hardware coherence fallback on sidecar miss or visible mismatch). When
    /// no sidecar is present, takes the sidecar-miss branch (visible low bit
    /// alone: 8 if set, 1 if clear).
    ///
    /// RGBA32 carries coverage in the top three bits of its fourth byte,
    /// which the reference reads the same way.
    #[cfg(test)]
    fn coverage(
        self,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
        hidden_coverage: Option<&RdramHiddenCoverage>,
        source_x: u64,
        source_y: u64,
    ) -> u8 {
        let address = self.pixel_address(source_x, source_y);
        match self.pixel_type {
            ViPixelType::Rgba16 => {
                let visible = memory.read_u16(address);
                if let Some(hidden) = hidden_coverage {
                    hidden.rgba16_coverage(address.offset(), visible).count()
                } else {
                    let low_bit = (visible & 1) as u8;
                    let stored = (low_bit << 2) | if low_bit == 0 { 0 } else { 3 };
                    (stored & 7) + 1
                }
            }
            ViPixelType::Rgba32 => {
                let stored = memory.read_u8(
                    address
                        .checked_add(3)
                        .expect("VI RGBA32 coverage address overflow"),
                ) >> 5;
                (stored & 7) + 1
            }
            ViPixelType::Blank | ViPixelType::Reserved | ViPixelType::Unspecified => {
                unreachable!("SourceGeometry::derive admits only Rgba16 and Rgba32")
            }
        }
    }

    /// The lane-mapped physical address of one source pixel.
    #[inline]
    fn pixel_address(self, source_x: u64, source_y: u64) -> fn64_runtime::RdramAddr {
        let index = source_y * u64::from(self.stride_pixels) + source_x;
        let byte_offset = index * u64::from(self.bytes_per_pixel);
        let logical = u64::from(self.origin)
            .checked_add(byte_offset)
            .expect("VI source pixel address overflow");
        let logical = u32::try_from(logical).expect("validated VI source address exceeds u32");
        fn64_runtime::RdramAddr::from_offset(logical)
    }

    /// Decode one RGBA16 source pixel and its coverage count (`1..=8`) from an
    /// already lane-mapped address. Split out of the former per-pixel
    /// `sample_and_coverage` match arm -- the decode is unchanged -- so
    /// [`SourcePlane::load`] can hoist the pixel-type branch out of its row
    /// loops instead of re-matching every pixel.
    #[inline]
    fn sample_rgba16_and_coverage(
        self,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
        hidden_coverage: Option<&RdramHiddenCoverage>,
        address: fn64_runtime::RdramAddr,
    ) -> ([u8; 4], u8) {
        let pixel = memory.read_u16(address);
        let rgba = [
            expand_five_bit(((pixel >> 11) & 0x1f) as u8),
            expand_five_bit(((pixel >> 6) & 0x1f) as u8),
            expand_five_bit(((pixel >> 1) & 0x1f) as u8),
            255,
        ];
        let cov = if let Some(hidden) = hidden_coverage {
            hidden.rgba16_coverage(address.offset(), pixel).count()
        } else {
            let low_bit = (pixel & 1) as u8;
            let stored = (low_bit << 2) | if low_bit == 0 { 0 } else { 3 };
            (stored & 7) + 1
        };
        (rgba, cov)
    }

    /// Decode one RGBA32 source pixel and its coverage count (`1..=8`) from an
    /// already lane-mapped address; the RGBA32 sibling of
    /// [`Self::sample_rgba16_and_coverage`], unchanged from the former
    /// per-pixel match arm.
    #[inline]
    fn sample_rgba32_and_coverage(
        self,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
        address: fn64_runtime::RdramAddr,
    ) -> ([u8; 4], u8) {
        let red = memory.read_u8(address);
        let green = memory.read_u8(
            address
                .checked_add(1)
                .expect("VI RGBA32 green address overflow"),
        );
        let blue = memory.read_u8(
            address
                .checked_add(2)
                .expect("VI RGBA32 blue address overflow"),
        );
        let alpha_coverage = memory.read_u8(
            address
                .checked_add(3)
                .expect("VI RGBA32 alpha address overflow"),
        );
        let alpha5 = alpha_coverage & 0x1f;
        let cov = ((alpha_coverage >> 5) & 7) + 1;
        ([red, green, blue, (alpha5 << 3) | (alpha5 >> 2)], cov)
    }

    /// Byte-level hull in native-word-swizzled RDRAM storage covering every byte
    /// read by this validated geometry.
    fn storage_hull(self) -> (usize, usize) {
        let row_bytes = usize::try_from(self.stride_pixels).expect("VI stride fits usize")
            * usize::from(self.bytes_per_pixel);
        let byte_len = row_bytes * usize::try_from(self.rows).expect("VI rows fit usize");
        let logical_start = usize::try_from(self.origin).expect("VI origin fits usize");
        let logical_end = logical_start + byte_len;
        (logical_start & !3, (logical_end + 3) & !3)
    }
}

/// Exact single-entry cache for repeated identical VI fields (e.g. 20/30 Hz
/// games scanned out at 60 Hz). Every input to scanout before gamma dither --
/// the VI register image, blank/fade/repeat flags, and the exact backing-storage
/// bytes and hidden coverage of the source span -- is verified before reusing
/// the scanned RGBA8 output. Coverage is compared by content: drawing the back
/// buffer publishes a new snapshot while the front buffer's samples stay the
/// same. Gamma dither draws fresh noise each field, so it is applied to a copy
/// after the lookup.
#[derive(Default)]
pub(crate) struct ViScanoutCache {
    entry: Option<ViScanoutCacheEntry>,
}

struct ViScanoutCacheEntry {
    blanked: bool,
    fade: Option<u16>,
    repeat_line: bool,
    scanout: fn64_render::ViScanoutState,
    deblur: ViDeblurMode,
    hidden_coverage: Option<std::sync::Arc<RdramHiddenCoverage>>,
    storage_start: usize,
    raw_storage: Vec<u8>,
    width: u32,
    height: u32,
    /// The filtered field before gamma dither.
    rgba8: Vec<u8>,
}

impl ViScanoutCache {
    fn same_hidden_coverage(
        cached: &Option<std::sync::Arc<RdramHiddenCoverage>>,
        current: Option<&std::sync::Arc<RdramHiddenCoverage>>,
        source_span: std::ops::Range<usize>,
    ) -> bool {
        match (cached.as_ref(), current) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                std::sync::Arc::ptr_eq(a, b) || a.same_samples(b, source_span)
            }
            _ => false,
        }
    }
}

/// Scan one VI field out of guest physical RDRAM.
///
/// `vi` must carry a live register image; a caller holding only
/// `ViScanoutState::BackendOnly` has no origin, stride, or window to read
/// through and is rejected here rather than given a synthesized geometry.
pub(crate) fn scan_out_rgba5551_source_field(
    vi: ViPresentation,
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
) -> Result<Option<fn64_render::PresentedSourceField>, RenderError> {
    let Some(registers) = vi.scanout.registers() else {
        return Err(RenderError::Backend {
            backend: "render-wgpu-source-field",
            reason: "a live source field requires complete VI registers".to_string(),
        });
    };
    let Some(window) = registers.active_window() else {
        return Ok(None);
    };
    if registers.width() == 0
        || (!vi.blanked && registers.filters().pixel_type != ViPixelType::Rgba16)
    {
        return Ok(None);
    }
    let origin = registers.origin();
    let stride = registers.width();
    let height = window.output_height();
    if !origin.is_multiple_of(4) {
        return Err(RenderError::InvalidViSourceAlignment {
            origin,
            bytes_per_pixel: 2,
        });
    }
    let byte_len = usize::try_from(stride)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(2))
        .ok_or_else(|| RenderError::Backend {
            backend: "render-wgpu-source-field",
            reason: "RGBA5551 source-field footprint overflow".to_string(),
        })?;
    let end = usize::try_from(origin)
        .ok()
        .and_then(|origin| origin.checked_add(byte_len))
        .ok_or_else(|| RenderError::Backend {
            backend: "render-wgpu-source-field",
            reason: "RGBA5551 source-field end overflow".to_string(),
        })?;
    if !vi.blanked && end > memory.len() {
        return Err(RenderError::InvalidViSourceBounds {
            origin,
            stride_pixels: stride,
            rows: u64::from(height),
            bytes_per_pixel: 2,
            rdram_len: memory.len(),
        });
    }
    let pixels = usize::try_from(stride)
        .expect("VI stride fits usize")
        .checked_mul(usize::try_from(height).expect("VI height fits usize"))
        .expect("validated source-field pixel count");
    let mut rgba8 = Vec::with_capacity(pixels * 4);
    if vi.blanked || registers.filters().pixel_type == ViPixelType::Blank {
        rgba8.resize(pixels * 4, 0);
        for alpha in rgba8.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
    } else {
        for pixel in 0..pixels {
            let offset = u32::try_from(pixel.checked_mul(2).expect("pixel offset overflow"))
                .expect("validated source-field byte offset fits u32");
            let value = memory.read_u16(
                fn64_runtime::RdramAddr::from_offset(origin)
                    .checked_add(offset)
                    .expect("validated source-field address"),
            );
            rgba8.extend_from_slice(&fn64_render::presented_rgba5551_to_rgba8888(value));
        }
    }
    fn64_render::PresentedSourceField::rgba5551(vi, origin, stride, height, rgba8).map(Some)
}

/// Classify NTSC (60 Hz) vs PAL (50 Hz) from the live `VI_V_SYNC` register
/// using the same V_SYNC threshold as [`visible_columns`] (`paraLLEl-RDP`
/// `video_interface.cpp`: NTSC ~525, PAL ~625).
pub(crate) fn vi_standard_from_registers(
    registers: ViScanoutRegisters,
) -> crate::interpolation::ViStandard {
    const NTSC_V_SYNC: u32 = 525;
    const V_SYNC_WORD: usize = 6;
    if registers.words()[V_SYNC_WORD] & 0x3ff > NTSC_V_SYNC + 25 {
        crate::interpolation::ViStandard::Pal50
    } else {
        crate::interpolation::ViStandard::Ntsc60
    }
}

/// The active output columns a display shows.
///
/// The VI blanks the first eight and last seven dots of the active line. A
/// window reaching past the 640-dot active area loses the dots outside it
/// instead: paraLLEl-RDP's `video_interface.cpp` waives the guard band on a
/// side it had to clamp ("reference weirdness"), which this follows. PAL and
/// NTSC lines start their active area at different dots, told apart by V_SYNC
/// as that file does. A window with no active dot programs no display mode, so
/// it keeps its columns.
pub(crate) fn visible_columns(registers: ViScanoutRegisters) -> std::ops::Range<u32> {
    const ACTIVE_DOTS: i32 = 640;
    const NTSC_ACTIVE_START: i32 = 108;
    const PAL_ACTIVE_START: i32 = 128;
    let Some(window) = registers.active_window() else {
        return 0..0;
    };
    let width = window.output_width();
    let pal = vi_standard_from_registers(registers) == crate::interpolation::ViStandard::Pal50;
    let active = if pal {
        PAL_ACTIVE_START
    } else {
        NTSC_ACTIVE_START
    };
    let start = (window.horizontal_register() >> 16) as i32 - active;
    let end = start + width as i32;
    if end <= 0 || start >= ACTIVE_DOTS {
        return 0..width;
    }
    let first = if start < 0 { -start } else { 8 };
    let limit = if end > ACTIVE_DOTS {
        ACTIVE_DOTS - start
    } else {
        width as i32 - 7
    };
    let first = first.clamp(0, width as i32) as u32;
    first..(limit.max(0) as u32).clamp(first, width)
}

/// Black out every pixel of `field` a display's guard bands hide.
pub(crate) fn blank_guard_bands(field: &mut PresentedField) {
    let Some(registers) = field.presentation.scanout.registers() else {
        return;
    };
    let visible = visible_columns(registers);
    if field.width == 0 {
        return;
    }
    let (start, end) = (visible.start as usize * 4, visible.end as usize * 4);
    for row in field.rgba8.chunks_exact_mut(field.width as usize * 4) {
        let (head, tail) = row.split_at_mut(end);
        for pixel in head[..start]
            .chunks_exact_mut(4)
            .chain(tail.chunks_exact_mut(4))
        {
            pixel.copy_from_slice(&[0, 0, 0, 255]);
        }
    }
}

#[cfg(test)]
pub(crate) fn scan_out_guest_rdram(
    vi: ViPresentation,
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
) -> Result<PresentedField, RenderError> {
    scan_out_guest_rdram_with_hidden_coverage(vi, memory, None)
}

#[cfg(test)]
pub(crate) fn scan_out_guest_rdram_cached(
    vi: ViPresentation,
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
    hidden_coverage: Option<&std::sync::Arc<RdramHiddenCoverage>>,
    cache: &mut ViScanoutCache,
) -> Result<PresentedField, RenderError> {
    scan_out_guest_rdram_cached_with_deblur(vi, memory, hidden_coverage, cache, false)
}

#[cfg(test)]
pub(crate) fn scan_out_guest_rdram_cached_with_deblur(
    vi: ViPresentation,
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
    hidden_coverage: Option<&std::sync::Arc<RdramHiddenCoverage>>,
    cache: &mut ViScanoutCache,
    deblur: bool,
) -> Result<PresentedField, RenderError> {
    let mut pass = CpuViScanoutPass;
    scan_out_guest_rdram_cached_with_pass(
        &mut pass,
        vi,
        memory,
        hidden_coverage,
        cache,
        ViDeblurMode::from_flag(deblur),
    )
}

pub(crate) fn scan_out_guest_rdram_cached_with_pass<P: ViScanoutPass>(
    pass: &mut P,
    vi: ViPresentation,
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
    hidden_coverage: Option<&std::sync::Arc<RdramHiddenCoverage>>,
    cache: &mut ViScanoutCache,
    deblur: ViDeblurMode,
) -> Result<PresentedField, RenderError> {
    let deblur_flag = deblur.is_crisp();
    let Some(registers) = vi.scanout.registers() else {
        return scan_out_guest_rdram_with_pass(
            pass,
            vi,
            memory,
            hidden_coverage.map(std::sync::Arc::as_ref),
            deblur,
        );
    };
    admitted_filters(vi).map_err(ViScanoutRefusal::into_error)?;
    let filters = vi.scanout.filters();
    let Some((geometry, output_width, output_height)) = SourceGeometry::derive(vi, registers)?
    else {
        return scan_out_guest_rdram_with_pass(
            pass,
            vi,
            memory,
            hidden_coverage.map(std::sync::Arc::as_ref),
            deblur,
        );
    };
    let geometry = geometry.bounded(memory.len(), filters)?;
    let (storage_start, storage_end) = geometry.storage_hull();
    let storage_len = storage_end - storage_start;
    #[cfg(feature = "field-costs")]
    let lookup =
        fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::CacheLookup);
    if let Some(entry) = cache.entry.as_mut() {
        if entry.blanked == vi.blanked
            && entry.fade == vi.fade
            && entry.repeat_line == vi.repeat_line
            && entry.scanout == vi.scanout
            && entry.deblur == deblur
            && entry.width == output_width
            && entry.height == output_height
            && entry.storage_start == storage_start
            && entry.raw_storage.len() == storage_len
            && ViScanoutCache::same_hidden_coverage(
                &entry.hidden_coverage,
                hidden_coverage,
                storage_start..storage_end,
            )
            && memory.storage_range_equals(storage_start, &entry.raw_storage)
        {
            #[cfg(feature = "field-costs")]
            drop(lookup);
            // Release the older snapshot's pages; later lookups match by pointer.
            #[cfg(feature = "field-costs")]
            let hit_copy = fn64_runtime::field_costs::picture(
                fn64_runtime::field_costs::Picture::CacheHitCopy,
            );
            entry.hidden_coverage = hidden_coverage.cloned();
            let mut field = PresentedField {
                width: entry.width,
                height: entry.height,
                rgba8: entry.rgba8.clone(),
                presentation: vi,
            };
            #[cfg(feature = "field-costs")]
            drop(hit_copy);
            if filters.gamma_dither {
                #[cfg(feature = "field-costs")]
                let _dither = fn64_runtime::field_costs::picture(
                    fn64_runtime::field_costs::Picture::RepeatDither,
                );
                apply_gamma_dither(&mut field.rgba8, vi.noise_seed);
            }
            report_field(&field, filters, deblur_flag);
            return Ok(field);
        }
    }

    #[cfg(feature = "field-costs")]
    drop(lookup);
    let mut field = scan_out_with_gamma_dither(
        pass,
        vi,
        memory,
        hidden_coverage.map(std::sync::Arc::as_ref),
        deblur,
        GammaDitherStage::Caller,
    )?;
    #[cfg(feature = "field-costs")]
    let fill = fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::CacheFill);
    let mut raw_storage = cache
        .entry
        .take()
        .map(|entry| entry.raw_storage)
        .unwrap_or_default();
    memory.copy_storage_range(storage_start, storage_len, &mut raw_storage);
    cache.entry = Some(ViScanoutCacheEntry {
        blanked: vi.blanked,
        fade: vi.fade,
        repeat_line: vi.repeat_line,
        scanout: vi.scanout,
        deblur,
        hidden_coverage: hidden_coverage.cloned(),
        storage_start,
        raw_storage,
        width: field.width,
        height: field.height,
        rgba8: field.rgba8.clone(),
    });
    #[cfg(feature = "field-costs")]
    drop(fill);
    if filters.gamma_dither {
        #[cfg(feature = "field-costs")]
        let _cost = fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::Dither);
        apply_gamma_dither(&mut field.rgba8, vi.noise_seed);
    }
    report_field(&field, filters, deblur_flag);
    Ok(field)
}

#[cfg(test)]
pub(crate) fn scan_out_guest_rdram_with_hidden_coverage(
    vi: ViPresentation,
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
    hidden_coverage: Option<&RdramHiddenCoverage>,
) -> Result<PresentedField, RenderError> {
    scan_out_guest_rdram_with_options(vi, memory, hidden_coverage, false)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn scan_out_guest_rdram_with_options(
    vi: ViPresentation,
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
    hidden_coverage: Option<&RdramHiddenCoverage>,
    deblur: bool,
) -> Result<PresentedField, RenderError> {
    let mut pass = CpuViScanoutPass;
    scan_out_guest_rdram_with_pass(
        &mut pass,
        vi,
        memory,
        hidden_coverage,
        ViDeblurMode::from_flag(deblur),
    )
}

pub(crate) fn scan_out_guest_rdram_with_pass<P: ViScanoutPass>(
    pass: &mut P,
    vi: ViPresentation,
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
    hidden_coverage: Option<&RdramHiddenCoverage>,
    deblur: ViDeblurMode,
) -> Result<PresentedField, RenderError> {
    let field = scan_out_with_gamma_dither(
        pass,
        vi,
        memory,
        hidden_coverage,
        deblur,
        GammaDitherStage::InPass,
    )?;
    report_field(&field, vi.scanout.filters(), deblur.is_crisp());
    Ok(field)
}

/// Who applies a gamma dither the VI registers ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GammaDitherStage {
    InPass,
    /// The caller, which needs the field before the noise.
    Caller,
}

fn scan_out_with_gamma_dither<P: ViScanoutPass>(
    pass: &mut P,
    vi: ViPresentation,
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
    hidden_coverage: Option<&RdramHiddenCoverage>,
    deblur: ViDeblurMode,
    gamma_dither: GammaDitherStage,
) -> Result<PresentedField, RenderError> {
    let Some(registers) = vi.scanout.registers() else {
        return Err(RenderError::Backend {
            backend: "render-wgpu-vi-scanout",
            reason: "physical VI presentation requires a live fourteen-word register image; \
                     ViScanoutState::BackendOnly carries no origin, stride, or active window"
                .to_string(),
        });
    };
    let Some((cpu_source, output_dimensions)) =
        CpuFramebufferSlice::validate(vi, registers, memory, hidden_coverage)?
    else {
        // A blanked or not-yet-programmed field is black at the programmed
        // output rectangle, and empty when there is no rectangle at all.
        // This is the VI's own behavior, not a fallback substituting for a
        // read this module could not perform.
        let (width, height) = match registers.active_window() {
            Some(window) => (window.output_width(), window.output_height()),
            None => (0, 0),
        };
        let mut rgba8 = vec![0u8; (width as usize) * (height as usize) * 4];
        for pixel in rgba8.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        let field = PresentedField {
            width,
            height,
            rgba8,
            presentation: vi,
        };
        return Ok(field);
    };

    let filter_config =
        ViFilterConfig::from_presentation(vi, registers, cpu_source.format, deblur)?;
    let filter_config = match gamma_dither {
        GammaDitherStage::InPass => filter_config,
        GammaDitherStage::Caller => filter_config.without_gamma_dither(),
    };
    let mut rgba8 = Vec::new();
    let request = ViScanoutRequest {
        source: ViScanoutSource::Cpu(cpu_source),
        output_dimensions,
        filters: filter_config,
    };
    pass.execute(request, PresentTarget::CpuRgba8(&mut rgba8))?;

    let field = PresentedField {
        width: output_dimensions.width(),
        height: output_dimensions.height(),
        rgba8,
        presentation: vi,
    };
    Ok(field)
}

/// Exact execution-shape selector for the dither-restoration plus bilinear-
/// resampling pair. The exact row stream is the production default;
/// `FN64_VI_ROW_STREAM=0` retains the whole-plane implementation as an
/// explicit same-binary measurement control. The older dither selectors take
/// precedence when any of them disables the execution shape this
/// implementation preserves.
fn vi_row_stream_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        parse_vi_row_stream_selector(crate::diag_env::diag_env("FN64_VI_ROW_STREAM"))
    })
}

/// Takes `Option` rather than `Result` since task 2.2b: the crate's single
/// permitted read site (`crate::diag_env`) folds "unset" and "not valid
/// Unicode" into one `None`, so the two former `Err` arms collapse into the
/// one absent arm. The `0`/`1`/anything-else arms are unchanged.
fn parse_vi_row_stream_selector(value: Option<String>) -> bool {
    match value {
        Some(value) if value == "0" => false,
        Some(value) if value == "1" => true,
        Some(value) => panic!("FN64_VI_ROW_STREAM must be exactly 0 or 1, got {value:?}"),
        None => true,
    }
}

/// VI STATUS bit 2's gamma dither: stochastically round each RGB channel of
/// the presented field to seven bits, then expand it back to this module's
/// eight-bit storage.
///
/// **Both halves come from `fn64_render::vi_public_filters`, the shared
/// crate this module already imports one filter from.**
/// [`gamma_dither_quantize_bounded_v1`] is the quantizer and
/// [`reference_noise_bit_v1`] is the bit stream, and
/// `fn64-render-reference`'s `apply_gamma_dither`
/// (`crates/fn64-render-reference/src/vi.rs:590-600`) is the same two calls
/// over the same seed, pixel index and channel index. Neither lane
/// implements a generator of its own; there is exactly one, and it is
/// public.
///
/// This module previously refused bit 2 outright, on the stated ground that
/// gamma dither "needs a retrace-seeded noise generator this module does not
/// own." The generator was already public in the crate this file's `use`
/// statement names, alongside `restore_rgba16_component_bounded_v1` -- which
/// this module does call. The refusal was a stale nonclaim, not a
/// capability gap, so it is removed rather than narrowed.
///
/// **What this is NOT.** `VI_PUBLIC_FILTER_POLICY_ID`'s own header says it:
/// public documentation specifies fresh random low-bit noise before the
/// final seven-bit quantization but publishes no silicon generator, seed, or
/// advancement. `reference_noise_bit_v1` is fn64's declared deterministic
/// policy (`fn64.vi-public-filters.bounded-v1`), and this function inherits
/// that status exactly -- an executable cross-backend contract, not a claim
/// about the RDP's random stream. The quantizer half *is* the documented
/// mechanism; only the bit source is policy.
///
/// Alpha is untouched, matching both the reference and the public
/// description: gamma dither is an RGB output-stage filter.
///
/// Ordering: last, after resampling. The reference composes it the same way
/// (`vi.rs:126-133`, gamma then gamma dither, both after `apply_resampling`),
/// and it is the only sensible order for a filter whose whole purpose is to
/// shape the final quantization to the DAC. `ViScanoutRefusal::Gamma`
/// still refuses bit 3, so the reference's gamma-then-dither pair is not
/// reachable here in its two-filter form; the relative order is recorded so
/// that a later gamma implementation inserts itself before this call rather
/// than after.
/// VI STATUS bit 3: deterministic integer square-root gamma transfer matching
/// `fn64-render-reference/src/vi.rs`'s `apply_gamma` (`(u32::from(c) * 255).isqrt()`).
/// Like `apply_gamma_dither`, this is fn64's declared cross-backend policy rather
/// than a claim about the unpublished silicon gamma ROM.
fn apply_gamma(rgba8: &mut [u8]) {
    for pixel in rgba8.chunks_exact_mut(4) {
        for channel in &mut pixel[..3] {
            *channel = (u32::from(*channel) * 255).isqrt() as u8;
        }
    }
}

fn apply_gamma_dither(rgba8: &mut [u8], seed: u64) {
    // Unroll the three RGB channels per pixel so LLVM shares `seed ^ (idx * K)`
    // and schedules the three independent SplitMix64 mixes in parallel while
    // keeping `fn64_render::vi_public_filters` as the single source of truth.
    for (pixel_index, pixel) in rgba8.chunks_exact_mut(4).enumerate() {
        let idx = pixel_index as u64;
        pixel[0] =
            gamma_dither_quantize_bounded_v1(pixel[0], reference_noise_bit_v1(seed, idx, 0));
        pixel[1] =
            gamma_dither_quantize_bounded_v1(pixel[1], reference_noise_bit_v1(seed, idx, 1));
        pixel[2] =
            gamma_dither_quantize_bounded_v1(pixel[2], reference_noise_bit_v1(seed, idx, 2));
    }
}

/// Emit one line per presented field under `FN64_VI_FIELD_DIGEST`.
///
/// This exists because the shell's own window blit does **not** go through
/// this module -- `fn64-shell`'s `present()` reads guest RDRAM directly with
/// `rgba5551_to_rgba8888`, so an F2 screenshot shows that path's output and
/// is not evidence about this one. Without this line, "the filters ran on
/// the real ROM" would be an inference from the absence of a refusal rather
/// than an observation of the pixels.
///
/// The digest is FNV-1a over the presented bytes. It is a comparison key
/// for "did this field change / is it uniform", never a correctness claim.
fn report_field(field: &PresentedField, filters: ViFilterControl, deblur: bool) {
    if !crate::diag_env::diag_env_present("FN64_VI_FIELD_DIGEST") {
        return;
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static ORDINAL: AtomicU64 = AtomicU64::new(0);
    let ordinal = ORDINAL.fetch_add(1, Ordering::Relaxed);
    let mut digest = 0xcbf2_9ce4_8422_2325u64;
    for byte in &field.rgba8 {
        digest ^= u64::from(*byte);
        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let first = field.rgba8.first_chunk::<4>().copied().unwrap_or([0; 4]);
    let uniform = field
        .rgba8
        .chunks_exact(4)
        .all(|pixel| pixel == first.as_slice());
    eprintln!(
        "[fn64-vi-scanout] field {ordinal}: {}x{} pixel_type={:?} aa={:?} dither_filter={} \
         deblur={deblur} uniform={uniform} first={first:?} digest={digest:#018x}",
        field.width,
        field.height,
        filters.pixel_type,
        filters.antialias_mode,
        filters.dither_filter
    );
}

/// The source rectangle expanded to eight-bit RGBA, held whole so a
/// neighborhood filter can read pixels the output rectangle never samples.
///
/// The VI's post-filters run over the *source* plane, before the coordinate
/// generators pick output samples: US 6,166,748 Figures 34A/35M/35N order
/// the filtered line pair ahead of the interpolators, and
/// `fn64-render-reference`'s `scanout` composes them the same way
/// (`filter_scanout` mutates the source-sized buffer, then `apply_resampling`
/// consumes it). Restoring after resampling would read interpolated
/// neighbors that carry no five-bit dither, which is a different filter.
struct SourcePlane {
    width: usize,
    height: usize,
    /// Row-major RGBA8, `width * height * 4` bytes.
    rgba8: Vec<u8>,
    /// Per-pixel coverage count in `1..=8`, parallel to `rgba8`.
    ///
    /// **This is a RECONSTRUCTION of the hidden bits, not a read of them.**
    /// The N64 stores two hidden bits per RGBA16 halfword that no ordinary
    /// RDRAM read returns; combined with the visible low bit they carry the
    /// pixel's three-bit coverage. This backend has no access to those bits
    /// and does not synthesize a plausible value for them: it derives
    /// coverage from the visible low bit alone, which can express only the
    /// two saturated ends of the range (8 or 1) and **cannot represent any
    /// intermediate coverage 2..=7**. A pixel the RDP wrote with, say,
    /// coverage 4 is read here as coverage 1.
    ///
    /// That limitation is why `SilhouetteAntialias` still refuses: it
    /// consumes the coverage *magnitude* as a blend weight, and a filter
    /// weighted by a value this backend cannot represent would produce a
    /// confidently wrong image. Dither restoration is admitted because it
    /// uses coverage only as the boolean `== 8` gate selecting which pixels
    /// to restore, and never reads the magnitude -- so the reconstruction is
    /// exact on the one predicate restoration actually asks.
    ///
    /// **Named deviation.** `fn64-render-reference` keeps an
    /// `RdramHiddenBits` sidecar populated by its own rasterizer's
    /// `commit_color_image`, and consults it in `load_vi_source`
    /// (`crates/fn64-render-reference/src/backend/vi_source.rs:142-155`).
    /// This backend publishes color targets into guest RDRAM and reports
    /// `NonRdpWrite16Disposition::NoRustHiddenSidecar`
    /// (`crate::production`), so it holds no such map. It therefore takes
    /// exactly the branch the reference itself takes on a sidecar miss:
    /// `bits = if pixel & 1 == 0 { 0 } else { 3 }`, then
    /// `stored = ((pixel & 1) << 2) | bits`, then
    /// `Coverage::from_stored(stored) = (stored & 7) + 1`. That collapses to
    /// 8 for a set low bit and 1 for a clear one. The two backends agree
    /// pixel-for-pixel wherever the reference's map is also cold; where the
    /// reference has a tracked partial-coverage entry this backend reads
    /// full coverage instead.
    ///
    /// The target packers now put `Coverage::stored() >> 2` in the visible
    /// bit, matching the reference and RT64 encoding. Dither restoration's
    /// `coverage == 8` gate is therefore sound for full coverage. Silhouette
    /// AA still refuses because it consumes the complete magnitude and this
    /// lane still cannot retain the two hidden bits needed for counts 2..=7.
    coverage: Vec<u8>,
}

impl SourcePlane {
    fn load(
        geometry: SourceGeometry,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
        hidden_coverage: Option<&RdramHiddenCoverage>,
    ) -> Self {
        let width = geometry.stride_pixels as usize;
        let height = usize::try_from(geometry.rows).expect("validated VI source rows exceed usize");
        let mut rgba8 = vec![0u8; width * height * 4];
        let mut coverage = vec![0u8; width * height];
        // The pixel-type branch is loop-invariant, so it is resolved once here
        // rather than re-matched per pixel; each arm keeps its decode verbatim.
        match geometry.pixel_type {
            ViPixelType::Rgba16 => {
                for source_y in 0..height as u64 {
                    let row_base = source_y * width as u64;
                    for source_x in 0..width as u64 {
                        let address = geometry.pixel_address(source_x, source_y);
                        let (pixel, cov) = geometry.sample_rgba16_and_coverage(
                            memory,
                            hidden_coverage,
                            address,
                        );
                        let pixel_index = (row_base + source_x) as usize;
                        rgba8[pixel_index * 4..pixel_index * 4 + 4].copy_from_slice(&pixel);
                        coverage[pixel_index] = cov;
                    }
                }
            }
            ViPixelType::Rgba32 => {
                for source_y in 0..height as u64 {
                    let row_base = source_y * width as u64;
                    for source_x in 0..width as u64 {
                        let address = geometry.pixel_address(source_x, source_y);
                        let (pixel, cov) = geometry.sample_rgba32_and_coverage(memory, address);
                        let pixel_index = (row_base + source_x) as usize;
                        rgba8[pixel_index * 4..pixel_index * 4 + 4].copy_from_slice(&pixel);
                        coverage[pixel_index] = cov;
                    }
                }
            }
            ViPixelType::Blank | ViPixelType::Reserved | ViPixelType::Unspecified => {
                unreachable!("SourceGeometry::derive admits only Rgba16 and Rgba32")
            }
        }
        Self {
            width,
            height,
            rgba8,
            coverage,
        }
    }

    /// US 5,699,079's dither-restoration filter, VI STATUS bit 16.
    ///
    /// Each full-coverage RGBA16 component is recovered from the signed
    /// comparisons against its available 3x3 neighbors. The arithmetic is
    /// **not reimplemented here**: it is
    /// `fn64_render::vi_public_filters::restore_rgba16_component_bounded_v1`,
    /// the identical shared entry point `fn64-render-reference`'s
    /// `filter_scanout` calls, so the two backends cannot drift.
    ///
    /// Neighbors are read from a snapshot taken before any pixel is written,
    /// matching the reference's `let original = output.pixels.clone()` --
    /// filtering in place would feed already-restored components back in as
    /// neighbors and make the result scan-order dependent.
    fn restore_dither(&mut self) {
        self.restore_dither_with_parallelism(parallel_vi_dither_enabled());
    }

    fn restore_dither_with_parallelism(&mut self, parallel: bool) {
        self.restore_dither_with_options(parallel, grouped_vi_dither_enabled());
    }

    fn restore_dither_with_options(&mut self, parallel: bool, grouped_rgb: bool) {
        let original = self.rgba8.clone();
        self.restore_dither_from_snapshot(&original, parallel, grouped_rgb);
    }

    fn restore_dither_from_snapshot(&mut self, original: &[u8], parallel: bool, grouped_rgb: bool) {
        let row_bytes = self.width * 4;
        if parallel {
            let width = self.width;
            let height = self.height;
            let coverage = &self.coverage;
            let rgba8 = &mut self.rgba8;
            scanout_pool().install(|| {
                rgba8
                    .par_chunks_mut(row_bytes)
                    .enumerate()
                    .for_each(|(y, row)| {
                        restore_dither_row(row, y, width, height, original, coverage, grouped_rgb);
                    });
            });
        } else {
            for (y, row) in self.rgba8.chunks_mut(row_bytes).enumerate() {
                restore_dither_row(
                    row,
                    y,
                    self.width,
                    self.height,
                    original,
                    &self.coverage,
                    grouped_rgb,
                );
            }
        }
    }

    /// US 5,742,277 Figure 11 coverage silhouette antialiasing (VI STATUS AA
    /// modes 0 and 1), matching `fn64-render-reference/src/vi.rs`'s
    /// `filter_scanout` bit-for-bit.
    fn apply_silhouette_aa_from_snapshot(&mut self, original: &[u8], interlaced: bool) {
        let width = self.width;
        let height = self.height;
        let dy = if interlaced { 2usize } else { 1usize };
        let dy_signed = dy as isize;
        let neighbors_signed: [(isize, isize); 6] = [
            (-1, -dy_signed),
            (1, -dy_signed),
            (-2, 0),
            (2, 0),
            (-1, dy_signed),
            (1, dy_signed),
        ];
        let row_dy = dy * width;

        // Interior pixels form a rectangle with full above/below neighbor rows
        // and full left/right neighbors, so their six neighbors need no bounds
        // checks. Every pixel is independent -- each reads `original` and
        // `coverage` and writes only its own `rgba8` -- so resolving the
        // interior rectangle first and the border afterward yields the same
        // image as a single scan.
        if height > 2 * dy && width > 4 {
            for y in dy..(height - dy) {
                for x in 2..(width - 2) {
                    let pixel = y * width + x;
                    let cov = self.coverage[pixel];
                    if cov >= 8 {
                        continue;
                    }
                    let neighbors = [
                        pixel - row_dy - 1,
                        pixel - row_dy + 1,
                        pixel - 2,
                        pixel + 2,
                        pixel + row_dy - 1,
                        pixel + row_dy + 1,
                    ];
                    self.blend_silhouette_pixel(original, pixel, cov, &neighbors);
                }
            }
        }
        // Border pixels: everything outside the interior rectangle, using the
        // bounds-checked neighbor walk.
        let handle_border_pixel = |this: &mut Self, x: usize, y: usize| {
            let pixel = y * width + x;
            let cov = this.coverage[pixel];
            if cov >= 8 {
                return;
            }
            let mut neighbors = [0usize; 6];
            let mut count = 0;
            for (offset_x, offset_y) in neighbors_signed {
                let Some(nx) = x.checked_add_signed(offset_x) else {
                    continue;
                };
                let Some(ny) = y.checked_add_signed(offset_y) else {
                    continue;
                };
                if nx >= width || ny >= height {
                    continue;
                }
                neighbors[count] = ny * width + nx;
                count += 1;
            }
            this.blend_silhouette_pixel(original, pixel, cov, &neighbors[..count]);
        };
        for y in 0..height {
            if width > 4 && y >= dy && y + dy < height {
                for x in 0..2 {
                    handle_border_pixel(self, x, y);
                }
                for x in (width - 2)..width {
                    handle_border_pixel(self, x, y);
                }
            } else {
                for x in 0..width {
                    handle_border_pixel(self, x, y);
                }
            }
        }
    }

    /// One pixel's silhouette-AA blend. Counts the full-coverage neighbors and
    /// tracks their per-channel penultimate min/max as named scalars -- the
    /// former per-pixel closure with its inner `channel` loop unrolled -- then
    /// blends when at least three neighbors qualify. The arithmetic is the
    /// former `apply_silhouette_aa_from_snapshot` body verbatim.
    #[inline]
    fn blend_silhouette_pixel(
        &mut self,
        original: &[u8],
        pixel: usize,
        cov: u8,
        neighbors: &[usize],
    ) {
        let mut len = 0usize;
        let mut min1_r = 255u8;
        let mut min1_g = 255u8;
        let mut min1_b = 255u8;
        let mut min2_r = 255u8;
        let mut min2_g = 255u8;
        let mut min2_b = 255u8;
        let mut max1_r = 0u8;
        let mut max1_g = 0u8;
        let mut max1_b = 0u8;
        let mut max2_r = 0u8;
        let mut max2_g = 0u8;
        let mut max2_b = 0u8;
        for &neighbor in neighbors {
            if self.coverage[neighbor] != 8 {
                continue;
            }
            let base = neighbor * 4;
            len += 1;
            let v = original[base];
            if v <= min1_r {
                min2_r = min1_r;
                min1_r = v;
            } else if v < min2_r {
                min2_r = v;
            }
            if v >= max1_r {
                max2_r = max1_r;
                max1_r = v;
            } else if v > max2_r {
                max2_r = v;
            }
            let v = original[base + 1];
            if v <= min1_g {
                min2_g = min1_g;
                min1_g = v;
            } else if v < min2_g {
                min2_g = v;
            }
            if v >= max1_g {
                max2_g = max1_g;
                max1_g = v;
            } else if v > max2_g {
                max2_g = v;
            }
            let v = original[base + 2];
            if v <= min1_b {
                min2_b = min1_b;
                min1_b = v;
            } else if v < min2_b {
                min2_b = v;
            }
            if v >= max1_b {
                max2_b = max1_b;
                max1_b = v;
            } else if v > max2_b {
                max2_b = v;
            }
        }
        if len < 3 {
            return;
        }
        let fg_base = pixel * 4;
        let fg_weight = u16::from(cov);
        let bg_weight = 8 - fg_weight;
        let fg = original[fg_base];
        let low = fg.min(min2_r);
        let high = fg.max(max2_r);
        let bg = (i16::from(low) + i16::from(high) - i16::from(fg)).clamp(0, 255) as u8;
        let weighted = fg_weight * u16::from(fg) + bg_weight * u16::from(bg);
        self.rgba8[fg_base] = ((weighted + 4) / 8) as u8;
        let fg = original[fg_base + 1];
        let low = fg.min(min2_g);
        let high = fg.max(max2_g);
        let bg = (i16::from(low) + i16::from(high) - i16::from(fg)).clamp(0, 255) as u8;
        let weighted = fg_weight * u16::from(fg) + bg_weight * u16::from(bg);
        self.rgba8[fg_base + 1] = ((weighted + 4) / 8) as u8;
        let fg = original[fg_base + 2];
        let low = fg.min(min2_b);
        let high = fg.max(max2_b);
        let bg = (i16::from(low) + i16::from(high) - i16::from(fg)).clamp(0, 255) as u8;
        let weighted = fg_weight * u16::from(fg) + bg_weight * u16::from(bg);
        self.rgba8[fg_base + 2] = ((weighted + 4) / 8) as u8;
    }

    /// US 6,166,748 Video Interface divot median filter (VI STATUS bit 4),
    /// matching `fn64-render-reference/src/vi.rs`'s `apply_divot` bit-for-bit.
    fn apply_divot(&mut self) {
        if self.width < 3 {
            return;
        }
        let original = self.rgba8.clone();
        let width = self.width;
        for y in 0..self.height {
            for x in 1..width - 1 {
                let pixel = y * width + x;
                if (pixel - 1..=pixel + 1).all(|sample| self.coverage[sample] == 8) {
                    continue;
                }
                for channel in 0..3 {
                    let a = original[(pixel - 1) * 4 + channel];
                    let b = original[pixel * 4 + channel];
                    let c = original[(pixel + 1) * 4 + channel];
                    self.rgba8[pixel * 4 + channel] = a.max(b).min(a.min(b).max(c));
                }
            }
        }
    }

    #[cfg(test)]
    fn component(&self, x: usize, y: usize, channel: usize) -> u8 {
        self.rgba8[(y * self.width + x) * 4 + channel]
    }
}

/// Dedicated opt-in worker pool for VI scanout row parallelism (`FN64_PARALLEL_VI_DITHER=1`).
///
/// Scanout runs on the pump's UI-priority main thread at every VI edge.
/// `ThreadPool::install` from outside the pool parks the main thread waiting on
/// Default-QoS workers, which stalled `vi_present_ns` for up to 43.61–47.13 ms
/// under live non-build host contention. The default path therefore restores
/// rows inline on the calling thread; this pool stays available as an explicit
/// `FN64_PARALLEL_VI_DITHER=1` A/B control.
fn scanout_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(3)
            .thread_name(|index| format!("fn64-vi-scanout-{index}"))
            .build()
            .expect("build the VI scanout worker pool")
    })
}

fn parallel_vi_dither_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        parse_parallel_vi_dither_selector(crate::diag_env::diag_env("FN64_PARALLEL_VI_DITHER"))
    })
}

fn parse_parallel_vi_dither_selector(value: Option<String>) -> bool {
    match value {
        Some(value) if value == "0" => false,
        Some(value) if value == "1" => true,
        Some(value) => panic!("FN64_PARALLEL_VI_DITHER must be exactly 0 or 1, got {value:?}"),
        None => false,
    }
}

fn grouped_vi_dither_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(
        || match crate::diag_env::diag_env("FN64_GROUPED_VI_DITHER") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => panic!("FN64_GROUPED_VI_DITHER must be exactly 0 or 1, got {value:?}"),
            None => true,
        },
    )
}

fn typed_vi_dither_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| match crate::diag_env::diag_env("FN64_TYPED_VI_DITHER") {
        Some(value) if value == "0" => false,
        Some(value) if value == "1" => true,
        Some(value) => panic!("FN64_TYPED_VI_DITHER must be exactly 0 or 1, got {value:?}"),
        None => true,
    })
}

fn restore_dither_row(
    row: &mut [u8],
    y: usize,
    width: usize,
    height: usize,
    original: &[u8],
    coverage: &[u8],
    grouped_rgb: bool,
) {
    if grouped_rgb && typed_vi_dither_enabled() {
        return restore_dither_row_typed(row, y, width, height, original, coverage);
    }
    for x in 0..width {
        let pixel = y * width + x;
        if coverage[pixel] != 8 {
            continue;
        }
        if grouped_rgb {
            let center_offset = pixel * 4;
            let center = [
                original[center_offset] >> 3,
                original[center_offset + 1] >> 3,
                original[center_offset + 2] >> 3,
            ];
            let mut neighbors = [[0u8; 3]; 8];
            let mut count = 0;
            for neighbor_y in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                for neighbor_x in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                    if neighbor_x == x && neighbor_y == y {
                        continue;
                    }
                    let offset = (neighbor_y * width + neighbor_x) * 4;
                    neighbors[count] = [
                        original[offset] >> 3,
                        original[offset + 1] >> 3,
                        original[offset + 2] >> 3,
                    ];
                    count += 1;
                }
            }
            let restored = restore_rgba16_rgb_bounded_v1(center, &neighbors[..count]);
            row[x * 4..x * 4 + 3].copy_from_slice(&restored);
        } else {
            for channel in 0..3 {
                let center = original[pixel * 4 + channel] >> 3;
                let mut neighbors = [0u8; 8];
                let mut count = 0;
                for neighbor_y in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                    for neighbor_x in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                        if neighbor_x == x && neighbor_y == y {
                            continue;
                        }
                        neighbors[count] =
                            original[(neighbor_y * width + neighbor_x) * 4 + channel] >> 3;
                        count += 1;
                    }
                }
                row[x * 4 + channel] =
                    restore_rgba16_component_bounded_v1(center, &neighbors[..count]);
            }
        }
    }
}

fn restore_dither_pixel_boundary(
    row: &mut [u8],
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    original: &[u8],
    coverage: &[u8],
) {
    let pixel = y * width + x;
    if coverage[pixel] != 8 {
        return;
    }
    let center_offset = pixel * 4;
    let center = Rgba16Rgb5::from_expanded_rgba8([
        original[center_offset],
        original[center_offset + 1],
        original[center_offset + 2],
    ]);
    let mut neighbors = [Rgba16Rgb5::from_expanded_rgba8([0; 3]); 8];
    let mut count = 0;
    for neighbor_y in y.saturating_sub(1)..=(y + 1).min(height - 1) {
        for neighbor_x in x.saturating_sub(1)..=(x + 1).min(width - 1) {
            if neighbor_x == x && neighbor_y == y {
                continue;
            }
            let offset = (neighbor_y * width + neighbor_x) * 4;
            neighbors[count] = Rgba16Rgb5::from_expanded_rgba8([
                original[offset],
                original[offset + 1],
                original[offset + 2],
            ]);
            count += 1;
        }
    }
    let restored = restore_rgba16_rgb5_bounded_v1(center, &neighbors, count);
    row[x * 4..x * 4 + 3].copy_from_slice(&restored);
}

fn restore_dither_row_typed(
    row: &mut [u8],
    y: usize,
    width: usize,
    height: usize,
    original: &[u8],
    coverage: &[u8],
) {
    if width == 0 {
        return;
    }
    if y == 0 || y + 1 >= height || width < 3 {
        for x in 0..width {
            restore_dither_pixel_boundary(row, x, y, width, height, original, coverage);
        }
        return;
    }
    let row_bytes = width * 4;
    let prev_row = &original[(y - 1) * row_bytes..y * row_bytes];
    let curr_row = &original[y * row_bytes..(y + 1) * row_bytes];
    let next_row = &original[(y + 1) * row_bytes..(y + 2) * row_bytes];
    let cov_row = &coverage[y * width..(y + 1) * width];

    restore_dither_pixel_boundary(row, 0, y, width, height, original, coverage);
    restore_rgba16_rgba8_interior_bounded_v1(row, prev_row, curr_row, next_row, cov_row);
    restore_dither_pixel_boundary(row, width - 1, y, width, height, original, coverage);
}

/// One axis position resolved to a lower/upper source pair plus the U0.10
/// weight between them.
///
/// This is the same `AxisSample` split `fn64-render-reference` uses
/// (`crates/fn64-render-reference/src/vi.rs:390-419`), including its
/// `HeldLast` high-edge rule: at or past the last source sample both
/// endpoints collapse onto it and the fraction is forced to zero, so the
/// held edge is a repeat rather than an extrapolation. Recomputing it here
/// rather than importing keeps this module's U2.10 multiply-not-divide
/// convention (see the module header) as the single coordinate authority.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct AxisSample {
    lower: usize,
    upper: usize,
    fraction_u0_10: u16,
}

impl AxisSample {
    fn from_output(index: u32, axis: ViScaleAxis, source_extent: usize) -> Self {
        assert!(
            source_extent > 0,
            "VI resampling requires a nonempty source axis"
        );
        let position = u64::from(axis.offset_u2_10())
            .checked_add(
                u64::from(index)
                    .checked_mul(u64::from(axis.step_u2_10()))
                    .expect("VI source coordinate product overflow"),
            )
            .expect("VI source coordinate sum overflow");
        let integer = position >> ViScaleAxis::FRACTION_BITS;
        let last = source_extent - 1;
        if integer >= last as u64 {
            return Self {
                lower: last,
                upper: last,
                fraction_u0_10: 0,
            };
        }
        let lower = usize::try_from(integer).expect("in-range VI source coordinate exceeds usize");
        Self {
            lower,
            upper: lower + 1,
            fraction_u0_10: (position & u64::from(ViScaleAxis::ONE - 1)) as u16,
        }
    }
}

/// Round-to-nearest U2.10 linear interpolation.
///
/// Byte-for-byte `fn64-render-reference`'s `interpolate_u2_10`
/// (`crates/fn64-render-reference/src/vi.rs:434-443`), including the
/// `+ ONE / 2` rounding bias. The patents specify linear interpolation but
/// not the accumulator's tie behavior, so this shares fn64's bounded policy
/// rather than inventing a second one.
#[cfg(test)]
fn interpolate_u2_10(lower: u8, upper: u8, fraction_u0_10: u16) -> u8 {
    debug_assert!(fraction_u0_10 < ViScaleAxis::ONE);
    let upper_weight = u32::from(fraction_u0_10);
    let lower_weight = u32::from(ViScaleAxis::ONE) - upper_weight;
    ((u32::from(lower) * lower_weight
        + u32::from(upper) * upper_weight
        + u32::from(ViScaleAxis::ONE / 2))
        / u32::from(ViScaleAxis::ONE)) as u8
}

/// VI AA modes 0, 1 and 2: bilinear resampling, vertical pass then
/// horizontal.
///
/// The pass order is US 6,166,748 Figure 34A's and the reference's: vertical
/// interpolation between successive filtered lines produces a
/// `output_height x source_width` intermediate, and the horizontal pass then
/// interpolates that to the output width. Doing both in one pass over the
/// source would apply the horizontal weight to unfiltered rather than
/// vertically-blended samples.
///
/// Alpha is interpolated with the colour channels, matching the reference's
/// "all four stored host channels share this interpolation so identity
/// scanout preserves alpha". For an RGBA16 source every alpha is already
/// 255, so the pass is an identity on that channel.
fn resample_bilinear(
    plane: &SourcePlane,
    x_axis: ViScaleAxis,
    y_axis: ViScaleAxis,
    output_width: u32,
    output_height: u32,
) -> Vec<u8> {
    let width = output_width as usize;
    let height = output_height as usize;
    let row_bytes = plane.width * 4;
    let x_samples: Vec<_> = (0..output_width)
        .map(|x| AxisSample::from_output(x, x_axis, plane.width))
        .collect();
    let x_all_exact = x_samples.iter().all(|sample| sample.fraction_u0_10 == 0);
    let mut vertical = vec![0u8; row_bytes];
    let mut rgba8 = vec![0u8; width * height * 4];

    for (output_y, out_row) in rgba8.chunks_exact_mut(width * 4).enumerate() {
        let y_sample = AxisSample::from_output(output_y as u32, y_axis, plane.height);
        let lower_row = &plane.rgba8[y_sample.lower * row_bytes..(y_sample.lower + 1) * row_bytes];
        let source_row: &[u8] = if y_sample.lower == y_sample.upper || y_sample.fraction_u0_10 == 0
        {
            lower_row
        } else {
            let upper_row =
                &plane.rgba8[y_sample.upper * row_bytes..(y_sample.upper + 1) * row_bytes];
            let upper_weight = u32::from(y_sample.fraction_u0_10);
            let lower_weight = u32::from(ViScaleAxis::ONE) - upper_weight;
            for ((destination, &lo), &hi) in vertical.iter_mut().zip(lower_row).zip(upper_row) {
                *destination = ((u32::from(lo) * lower_weight
                    + u32::from(hi) * upper_weight
                    + u32::from(ViScaleAxis::ONE / 2))
                    >> ViScaleAxis::FRACTION_BITS) as u8;
            }
            &vertical
        };

        if x_all_exact {
            for (dst, sample) in out_row.chunks_exact_mut(4).zip(&x_samples) {
                let lower = sample.lower * 4;
                dst.copy_from_slice(&source_row[lower..lower + 4]);
            }
        } else {
            for (dst, sample) in out_row.chunks_exact_mut(4).zip(&x_samples) {
                let lower = sample.lower * 4;
                if sample.fraction_u0_10 == 0 {
                    dst.copy_from_slice(&source_row[lower..lower + 4]);
                } else {
                    let upper = sample.upper * 4;
                    let upper_weight = u32::from(sample.fraction_u0_10);
                    let lower_weight = u32::from(ViScaleAxis::ONE) - upper_weight;
                    let round = u32::from(ViScaleAxis::ONE / 2);
                    let lo = [
                        source_row[lower],
                        source_row[lower + 1],
                        source_row[lower + 2],
                        source_row[lower + 3],
                    ];
                    let hi = [
                        source_row[upper],
                        source_row[upper + 1],
                        source_row[upper + 2],
                        source_row[upper + 3],
                    ];
                    dst[0] = ((u32::from(lo[0]) * lower_weight
                        + u32::from(hi[0]) * upper_weight
                        + round)
                        >> ViScaleAxis::FRACTION_BITS) as u8;
                    dst[1] = ((u32::from(lo[1]) * lower_weight
                        + u32::from(hi[1]) * upper_weight
                        + round)
                        >> ViScaleAxis::FRACTION_BITS) as u8;
                    dst[2] = ((u32::from(lo[2]) * lower_weight
                        + u32::from(hi[2]) * upper_weight
                        + round)
                        >> ViScaleAxis::FRACTION_BITS) as u8;
                    dst[3] = ((u32::from(lo[3]) * lower_weight
                        + u32::from(hi[3]) * upper_weight
                        + round)
                        >> ViScaleAxis::FRACTION_BITS) as u8;
                }
            }
        }
    }
    rgba8
}

/// Exact row-stream form of source dither restoration followed by separable
/// bilinear resampling.
///
/// The immutable [`SourcePlane`] remains the neighborhood authority. Only the
/// deduplicated source rows named by the vertical coordinate generator are
/// restored, in parallel; one vertically interpolated row is then streamed at
/// a time. Every output row completes its vertical pass before its horizontal
/// pass. This preserves the current pass order and integer rounding while
/// avoiding both restoration of unsampled rows and the output-height by
/// source-width intermediate.
#[cfg(test)]
fn resample_bilinear_restored_row_stream(
    plane: &SourcePlane,
    x_axis: ViScaleAxis,
    y_axis: ViScaleAxis,
    output_width: u32,
    output_height: u32,
) -> Vec<u8> {
    resample_bilinear_restored_row_stream_with_parallel(
        plane,
        x_axis,
        y_axis,
        output_width,
        output_height,
        false,
    )
}

fn resample_bilinear_restored_row_stream_with_parallel(
    plane: &SourcePlane,
    x_axis: ViScaleAxis,
    y_axis: ViScaleAxis,
    output_width: u32,
    output_height: u32,
    parallel: bool,
) -> Vec<u8> {
    let width = output_width as usize;
    let height = output_height as usize;
    let x_samples: Vec<_> = (0..output_width)
        .map(|x| AxisSample::from_output(x, x_axis, plane.width))
        .collect();
    let y_samples: Vec<_> = (0..output_height)
        .map(|y| AxisSample::from_output(y, y_axis, plane.height))
        .collect();
    let mut required_rows: Vec<_> = y_samples
        .iter()
        .flat_map(|sample| [sample.lower, sample.upper])
        .collect();
    required_rows.sort_unstable();
    required_rows.dedup();
    let row_bytes = plane.width * 4;
    let mut restored_rows = vec![0u8; required_rows.len() * row_bytes];
    if parallel {
        scanout_pool().install(|| {
            restored_rows
                .par_chunks_mut(row_bytes)
                .zip(required_rows.par_iter().copied())
                .for_each(|(row, source_y)| {
                    row.copy_from_slice(&plane.rgba8[source_y * row_bytes..(source_y + 1) * row_bytes]);
                    restore_dither_row_typed(
                        row,
                        source_y,
                        plane.width,
                        plane.height,
                        &plane.rgba8,
                        &plane.coverage,
                    );
                });
        });
    } else {
        for (row, &source_y) in restored_rows.chunks_mut(row_bytes).zip(&required_rows) {
            row.copy_from_slice(&plane.rgba8[source_y * row_bytes..(source_y + 1) * row_bytes]);
            restore_dither_row_typed(
                row,
                source_y,
                plane.width,
                plane.height,
                &plane.rgba8,
                &plane.coverage,
            );
        }
    }
    let mut vertical = vec![0u8; plane.width * 4];
    let mut rgba8 = vec![0u8; width * height * 4];
    let x_all_exact = x_samples.iter().all(|sample| sample.fraction_u0_10 == 0);

    for (y_sample, out_row) in y_samples.iter().zip(rgba8.chunks_exact_mut(width * 4)) {
        let lower_index = required_rows
            .binary_search(&y_sample.lower)
            .expect("requested lower VI row was restored");
        let upper_index = required_rows
            .binary_search(&y_sample.upper)
            .expect("requested upper VI row was restored");
        let lower = &restored_rows[lower_index * row_bytes..(lower_index + 1) * row_bytes];
        let upper = &restored_rows[upper_index * row_bytes..(upper_index + 1) * row_bytes];

        let source_row: &[u8] = if lower_index == upper_index || y_sample.fraction_u0_10 == 0 {
            lower
        } else {
            let upper_weight = u32::from(y_sample.fraction_u0_10);
            let lower_weight = u32::from(ViScaleAxis::ONE) - upper_weight;
            for ((destination, &lo), &hi) in vertical.iter_mut().zip(lower).zip(upper) {
                *destination = ((u32::from(lo) * lower_weight
                    + u32::from(hi) * upper_weight
                    + u32::from(ViScaleAxis::ONE / 2))
                    >> ViScaleAxis::FRACTION_BITS) as u8;
            }
            &vertical
        };

        if x_all_exact {
            for (dst, sample) in out_row.chunks_exact_mut(4).zip(&x_samples) {
                let lower = sample.lower * 4;
                dst.copy_from_slice(&source_row[lower..lower + 4]);
            }
        } else {
            for (dst, sample) in out_row.chunks_exact_mut(4).zip(&x_samples) {
                let lower = sample.lower * 4;
                if sample.fraction_u0_10 == 0 {
                    dst.copy_from_slice(&source_row[lower..lower + 4]);
                } else {
                    let upper = sample.upper * 4;
                    let upper_weight = u32::from(sample.fraction_u0_10);
                    let lower_weight = u32::from(ViScaleAxis::ONE) - upper_weight;
                    for channel in 0..4 {
                        dst[channel] = ((u32::from(source_row[lower + channel]) * lower_weight
                            + u32::from(source_row[upper + channel]) * upper_weight
                            + u32::from(ViScaleAxis::ONE / 2))
                            >> ViScaleAxis::FRACTION_BITS) as u8;
                    }
                }
            }
        }
    }
    rgba8
}

/// VI AA mode 3: nearest-neighbor replication.
///
/// Preserves this module's original sampling exactly -- the coordinate
/// generators still run, but the lower resident sample is copied without
/// interpolation, which is `AxisSample::lower` and therefore the same index
/// [`source_index`] produced.
fn replicate(
    plane: &SourcePlane,
    x_axis: ViScaleAxis,
    y_axis: ViScaleAxis,
    output_width: u32,
    output_height: u32,
) -> Vec<u8> {
    let width = output_width as usize;
    let mut rgba8 = Vec::with_capacity(width * (output_height as usize) * 4);
    for output_y in 0..output_height {
        let source_y = AxisSample::from_output(output_y, y_axis, plane.height).lower;
        for output_x in 0..output_width {
            let source_x = AxisSample::from_output(output_x, x_axis, plane.width).lower;
            let offset = (source_y * plane.width + source_x) * 4;
            rgba8.extend_from_slice(&plane.rgba8[offset..offset + 4]);
        }
    }
    rgba8
}

#[cfg(test)]
mod tests;

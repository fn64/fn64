//! Strongly-typed VI scanout pass seam decoupling `CommittedViState` from
//! individual CPU/GPU scanout stages.
//!
//! Every boundary type here makes illegal states unrepresentable:
//! - [`ViPixelFormat`] admits only active pixel formats (`Rgba16`, `Rgba32`).
//! - [`ViDimensions`] and [`ViSourceStride`] guarantee nonzero extents.
//! - [`ViRdramOrigin`] proves format-specific byte alignment at construction.
//! - [`ViFilterConfig`] has private fields and validated constructors, rejecting
//!   invalid combinations (such as dither restoration on RGBA32) at construction.
//! - [`CpuFramebufferSlice`] vs. [`GpuFramebufferHandle`] separate CPU RDRAM
//!   residency from GPU-resident framebuffer handles at the type level, with
//!   validated alignment, buffer-size, and coverage invariants.
//! - [`PresentTarget`] binds the readback policy to the target variant so
//!   `ZeroReadback` cannot be paired with a CPU destination at compile time.

use std::num::NonZeroU32;

use fn64_render::{RenderError, ViPixelType, ViPresentation, ViScaleAxis, ViScanoutRegisters};

use super::{
    admitted_filters, apply_gamma, apply_gamma_dither, grouped_vi_dither_enabled,
    parallel_vi_dither_enabled, replicate, resample_bilinear,
    resample_bilinear_restored_row_stream_with_parallel, source_rows, typed_vi_dither_enabled,
    vi_row_stream_enabled, SourceGeometry, SourcePlane, ViScanoutRefusal,
};
use crate::targets::RdramHiddenCoverage;

/// Active VI pixel format (excludes `Blank`, `Reserved`, and `Unspecified`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ViPixelFormat {
    Rgba16,
    Rgba32,
}

impl ViPixelFormat {
    pub(crate) const fn bytes_per_pixel(self) -> u8 {
        match self {
            Self::Rgba16 => 2,
            Self::Rgba32 => 4,
        }
    }

    pub(crate) const fn as_vi_pixel_type(self) -> ViPixelType {
        match self {
            Self::Rgba16 => ViPixelType::Rgba16,
            Self::Rgba32 => ViPixelType::Rgba32,
        }
    }

    pub(crate) fn from_vi_pixel_type(pixel_type: ViPixelType) -> Result<Option<Self>, RenderError> {
        match pixel_type {
            ViPixelType::Blank => Ok(None),
            ViPixelType::Rgba16 => Ok(Some(Self::Rgba16)),
            ViPixelType::Rgba32 => Ok(Some(Self::Rgba32)),
            ViPixelType::Reserved => Err(ViScanoutRefusal::ReservedPixelType.into_error()),
            ViPixelType::Unspecified => Err(RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!(
                    "VI STATUS decoded to {pixel_type:?}, which no live register image produces"
                ),
            }),
        }
    }
}

/// Nonzero 2D pixel dimensions for a VI source rectangle or output field.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ViDimensions {
    width: NonZeroU32,
    height: NonZeroU32,
}

impl ViDimensions {
    pub(crate) fn new(width: u32, height: u32) -> Option<Self> {
        Some(Self {
            width: NonZeroU32::new(width)?,
            height: NonZeroU32::new(height)?,
        })
    }

    pub(crate) const fn width(self) -> u32 {
        self.width.get()
    }

    pub(crate) const fn height(self) -> u32 {
        self.height.get()
    }

    pub(crate) const fn width_usize(self) -> usize {
        self.width.get() as usize
    }

    pub(crate) const fn height_usize(self) -> usize {
        self.height.get() as usize
    }

    pub(crate) fn pixel_count(self) -> usize {
        self.width_usize()
            .checked_mul(self.height_usize())
            .expect("VI dimensions pixel count overflow")
    }

    pub(crate) fn rgba8_byte_len(self) -> usize {
        self.pixel_count()
            .checked_mul(4)
            .expect("VI dimensions RGBA8 byte length overflow")
    }
}

/// Nonzero source row stride in pixels (`VI_WIDTH`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ViSourceStride(NonZeroU32);

impl ViSourceStride {
    pub(crate) fn new(pixels: u32) -> Option<Self> {
        NonZeroU32::new(pixels).map(Self)
    }

    pub(crate) const fn pixels(self) -> u32 {
        self.0.get()
    }
}

/// Format-aligned physical RDRAM origin byte offset (`VI_ORIGIN` or relative
/// hull offset).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ViRdramOrigin(u32);

impl ViRdramOrigin {
    pub(crate) fn aligned(origin: u32, format: ViPixelFormat) -> Result<Self, RenderError> {
        let bpp = format.bytes_per_pixel();
        if !origin.is_multiple_of(u32::from(bpp)) {
            return Err(RenderError::InvalidViSourceAlignment {
                origin,
                bytes_per_pixel: bpp,
            });
        }
        Ok(Self(origin))
    }

    pub(crate) const fn byte_offset(self) -> u32 {
        self.0
    }
}

/// Deterministic noise seed for VI gamma-dither quantization.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ViNoiseSeed(pub(crate) u64);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ViDitherRestore {
    Disabled,
    Enabled,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ViSilhouetteAa {
    Disabled,
    Progressive,
    Interlaced,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ViDivotFilter {
    Disabled,
    Enabled,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ViResamplingMode {
    Replicate,
    Bilinear,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ViGammaMode {
    Linear,
    SqrtGamma,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ViGammaDither {
    Disabled,
    Enabled { noise_seed: ViNoiseSeed },
}

/// Presentation-only VI de-blur mode.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ViDeblurMode {
    /// Preserve full reference VI filtering (dither restore, AA, divot, bilinear).
    Reference,
    /// Presentation-only crisp output: skip VI softening filters and bilinear blur.
    CrispPresent,
}

impl ViDeblurMode {
    pub(crate) const fn from_flag(deblur: bool) -> Self {
        if deblur {
            Self::CrispPresent
        } else {
            Self::Reference
        }
    }

    pub(crate) const fn is_crisp(self) -> bool {
        matches!(self, Self::CrispPresent)
    }
}

/// Horizontal and vertical U2.10 coordinate generators.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViResampleAxes {
    pub(crate) x: ViScaleAxis,
    pub(crate) y: ViScaleAxis,
}

/// Validated, strongly-typed VI filter pipeline configuration bound to one
/// [`ViPixelFormat`]. All fields are private so invalid combinations (such as
/// dither restoration over RGBA32) are unrepresentable.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViFilterConfig {
    format: ViPixelFormat,
    dither_restore: ViDitherRestore,
    silhouette_aa: ViSilhouetteAa,
    divot: ViDivotFilter,
    resampling: ViResamplingMode,
    gamma: ViGammaMode,
    gamma_dither: ViGammaDither,
    deblur: ViDeblurMode,
    axes: ViResampleAxes,
}

impl ViFilterConfig {
    /// Construct a validated filter configuration for `format`. Rejects
    /// `ViDitherRestore::Enabled` over `ViPixelFormat::Rgba32`.
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        format: ViPixelFormat,
        dither_restore: ViDitherRestore,
        silhouette_aa: ViSilhouetteAa,
        divot: ViDivotFilter,
        resampling: ViResamplingMode,
        gamma: ViGammaMode,
        gamma_dither: ViGammaDither,
        deblur: ViDeblurMode,
        axes: ViResampleAxes,
    ) -> Result<Self, RenderError> {
        if dither_restore == ViDitherRestore::Enabled && format != ViPixelFormat::Rgba16 {
            return Err(ViScanoutRefusal::DitherRestorationNonRgba16.into_error());
        }
        Ok(Self {
            format,
            dither_restore,
            silhouette_aa,
            divot,
            resampling,
            gamma,
            gamma_dither,
            deblur,
            axes,
        })
    }

    /// Build a validated filter config from a live `ViPresentation` and active
    /// `ViPixelFormat`.
    pub(crate) fn from_presentation(
        vi: ViPresentation,
        registers: ViScanoutRegisters,
        format: ViPixelFormat,
        deblur: ViDeblurMode,
    ) -> Result<Self, RenderError> {
        admitted_filters(vi).map_err(ViScanoutRefusal::into_error)?;
        let filters = vi.scanout.filters();
        let resample = registers.resample();
        let dither_restore = if filters.dither_filter && format == ViPixelFormat::Rgba16 {
            ViDitherRestore::Enabled
        } else {
            ViDitherRestore::Disabled
        };
        let silhouette_aa = if !deblur.is_crisp() && filters.antialias_mode.silhouette_aa_enabled()
        {
            if resample.field.interlaced() {
                ViSilhouetteAa::Interlaced
            } else {
                ViSilhouetteAa::Progressive
            }
        } else {
            ViSilhouetteAa::Disabled
        };
        let divot = if filters.divot {
            ViDivotFilter::Enabled
        } else {
            ViDivotFilter::Disabled
        };
        let resampling = if !deblur.is_crisp() && filters.antialias_mode.resampling_enabled() {
            ViResamplingMode::Bilinear
        } else {
            ViResamplingMode::Replicate
        };
        let gamma = if filters.gamma {
            ViGammaMode::SqrtGamma
        } else {
            ViGammaMode::Linear
        };
        let gamma_dither = if filters.gamma_dither {
            ViGammaDither::Enabled {
                noise_seed: ViNoiseSeed(vi.noise_seed),
            }
        } else {
            ViGammaDither::Disabled
        };
        Self::new(
            format,
            dither_restore,
            silhouette_aa,
            divot,
            resampling,
            gamma,
            gamma_dither,
            deblur,
            ViResampleAxes {
                x: resample.x,
                y: resample.y,
            },
        )
    }

    pub(crate) const fn without_gamma_dither(self) -> Self {
        Self {
            gamma_dither: ViGammaDither::Disabled,
            ..self
        }
    }

    pub(crate) const fn format(self) -> ViPixelFormat {
        self.format
    }

    pub(crate) const fn dither_restore(self) -> ViDitherRestore {
        self.dither_restore
    }

    pub(crate) const fn silhouette_aa(self) -> ViSilhouetteAa {
        self.silhouette_aa
    }

    pub(crate) const fn divot(self) -> ViDivotFilter {
        self.divot
    }

    pub(crate) const fn resampling(self) -> ViResamplingMode {
        self.resampling
    }

    pub(crate) const fn gamma(self) -> ViGammaMode {
        self.gamma
    }

    pub(crate) const fn gamma_dither(self) -> ViGammaDither {
        self.gamma_dither
    }

    pub(crate) const fn deblur(self) -> ViDeblurMode {
        self.deblur
    }

    pub(crate) const fn axes(self) -> ViResampleAxes {
        self.axes
    }
}

/// Validated CPU-resident guest RDRAM source slice for VI scanout.
pub(crate) struct CpuFramebufferSlice<'a> {
    pub(crate) memory: &'a fn64_runtime::PhysicalRdramRead<'a>,
    pub(crate) origin: ViRdramOrigin,
    pub(crate) stride: ViSourceStride,
    pub(crate) source_dimensions: ViDimensions,
    pub(crate) format: ViPixelFormat,
    pub(crate) hidden_coverage: Option<&'a RdramHiddenCoverage>,
}

impl<'a> CpuFramebufferSlice<'a> {
    /// Validate origin alignment, stride, rows, and physical RDRAM bounds once.
    pub(crate) fn validate(
        vi: ViPresentation,
        registers: ViScanoutRegisters,
        memory: &'a fn64_runtime::PhysicalRdramRead<'a>,
        hidden_coverage: Option<&'a RdramHiddenCoverage>,
    ) -> Result<Option<(Self, ViDimensions)>, RenderError> {
        admitted_filters(vi).map_err(ViScanoutRefusal::into_error)?;
        let filters = vi.scanout.filters();
        let Some(window) = registers.active_window() else {
            return Ok(None);
        };
        if vi.source_blanked() {
            return Ok(None);
        }
        let Some(format) = ViPixelFormat::from_vi_pixel_type(filters.pixel_type)? else {
            return Ok(None);
        };
        let Some(output_dimensions) =
            ViDimensions::new(window.output_width(), window.output_height())
        else {
            return Err(RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!(
                    "VI active window has a zero output extent {}x{}",
                    window.output_width(),
                    window.output_height()
                ),
            });
        };
        let stride = ViSourceStride::new(registers.width())
            .expect("an unblanked source has a nonzero VI_WIDTH");
        let origin = ViRdramOrigin::aligned(registers.origin(), format)?;
        let rows_u64 = source_rows(registers, output_dimensions.height(), filters);
        let geometry = SourceGeometry {
            origin: origin.byte_offset(),
            stride_pixels: stride.pixels(),
            rows: rows_u64,
            bytes_per_pixel: format.bytes_per_pixel(),
            pixel_type: format.as_vi_pixel_type(),
        };
        let bounded = geometry.bounded(memory.len(), filters)?;
        let rows_u32 = u32::try_from(bounded.rows).expect("validated VI source rows fit u32");
        let source_dimensions = ViDimensions::new(stride.pixels(), rows_u32)
            .expect("validated VI source dimensions are nonzero");
        Ok(Some((
            Self {
                memory,
                origin,
                stride,
                source_dimensions,
                format,
                hidden_coverage,
            },
            output_dimensions,
        )))
    }

    pub(super) const fn geometry(&self) -> SourceGeometry {
        SourceGeometry {
            origin: self.origin.byte_offset(),
            stride_pixels: self.stride.pixels(),
            rows: self.source_dimensions.height() as u64,
            bytes_per_pixel: self.format.bytes_per_pixel(),
            pixel_type: self.format.as_vi_pixel_type(),
        }
    }
}

/// Validated linear pixel offset into a GPU-resident `rdp_color_cov` storage buffer.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PixelOffset(u32);

impl PixelOffset {
    pub(crate) const fn new(pixels: u32) -> Self {
        Self(pixels)
    }

    pub(crate) const fn get(self) -> u32 {
        self.0
    }
}

/// GPU-resident source backing for zero-readback VI scanout.
#[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
pub(crate) enum GpuFramebufferBacking<'a> {
    /// Resident GPU RGBA8 texture view (e.g. from `TrianglePipelineRenderer`
    /// presentation rasterization) with implicit full coverage (`8`).
    Rgba8Texture { view: &'a wgpu::TextureView },
    /// Resident GPU storage buffer holding native-word-swizzled RDRAM words
    /// plus an optional per-pixel coverage buffer (`u32` per pixel in `1..=8`,
    /// admitted only for `ViPixelFormat::Rgba16`).
    PackedRdramBuffer {
        buffer: &'a wgpu::Buffer,
        origin_offset: ViRdramOrigin,
        coverage: Option<&'a wgpu::Buffer>,
    },
    /// Device-resident `u32`-packed color+coverage storage buffer produced
    /// directly by `GpuRdpRasterSession::gpu_color_cov_buffer()`.
    ///
    /// Layout matches `GpuRdpRasterBackend`:
    /// - `Rgba16`: `u32` per pixel (`pixel16 | (cov << 16)` with exact `cov` in `1..=8`).
    /// - `Rgba32`: big-endian RGBA32 `u32` words in `[0..target_pixels]`.
    RdpColorCovBuffer {
        buffer: &'a wgpu::Buffer,
        /// Validated linear pixel offset `(vi_origin - target_base) / bpp`.
        pixel_offset: PixelOffset,
    },
}

/// Validated GPU-resident framebuffer handle for zero-readback VI scanout.
/// Fields are private so unaligned offsets, undersized buffers, stride
/// mismatches, or RGBA32 external-coverage pairings cannot be constructed.
#[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
pub(crate) struct GpuFramebufferHandle<'a> {
    backing: GpuFramebufferBacking<'a>,
    source_dimensions: ViDimensions,
    format: ViPixelFormat,
}

#[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
impl<'a> GpuFramebufferHandle<'a> {
    pub(crate) const fn from_rgba8_texture(
        view: &'a wgpu::TextureView,
        source_dimensions: ViDimensions,
        format: ViPixelFormat,
    ) -> Self {
        Self {
            backing: GpuFramebufferBacking::Rgba8Texture { view },
            source_dimensions,
            format,
        }
    }

    pub(crate) fn from_packed_rdram(
        buffer: &'a wgpu::Buffer,
        origin_offset: ViRdramOrigin,
        source_dimensions: ViDimensions,
        format: ViPixelFormat,
        coverage: Option<&'a wgpu::Buffer>,
    ) -> Result<Self, RenderError> {
        if coverage.is_some() && format != ViPixelFormat::Rgba16 {
            return Err(RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: "external GPU coverage buffer is only valid for ViPixelFormat::Rgba16"
                    .to_string(),
            });
        }
        let bpp = u64::from(format.bytes_per_pixel());
        let needed_bytes = u64::from(origin_offset.byte_offset())
            .checked_add((source_dimensions.pixel_count() as u64) * bpp)
            .ok_or_else(|| RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: "GPU packed RDRAM footprint overflow".to_string(),
            })?;
        if buffer.size() < needed_bytes {
            return Err(RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!(
                    "GPU packed RDRAM buffer ({} bytes) is smaller than required footprint ({needed_bytes} bytes)",
                    buffer.size()
                ),
            });
        }
        if let Some(cov_buf) = coverage {
            let needed_cov = (source_dimensions.pixel_count() as u64) * 4;
            if cov_buf.size() < needed_cov {
                return Err(RenderError::Backend {
                    backend: "render-wgpu-vi-scanout",
                    reason: format!(
                        "GPU coverage buffer ({} bytes) is smaller than required footprint ({needed_cov} bytes)",
                        cov_buf.size()
                    ),
                });
            }
        }
        Ok(Self {
            backing: GpuFramebufferBacking::PackedRdramBuffer {
                buffer,
                origin_offset,
                coverage,
            },
            source_dimensions,
            format,
        })
    }

    /// Construct a validated handle directly over a GPU-resident
    /// `GpuRdpRasterSession::gpu_color_cov_buffer()` storage buffer.
    ///
    /// Enforces format parity, origin alignment/containment inside `target_key`,
    /// and backing `wgpu::Buffer` byte capacity so out-of-bounds or mismatched
    /// GPU VI scanout is unrepresentable.
    pub(crate) fn from_rdp_color_cov_buffer(
        buffer: &'a wgpu::Buffer,
        target_key: crate::targets::ColorTargetKey,
        vi_origin: ViRdramOrigin,
        source_dimensions: ViDimensions,
        format: ViPixelFormat,
    ) -> Result<Self, RenderError> {
        let target_format = match target_key.format() {
            crate::targets::ColorTargetFormat::Index8 => {
                return Err(RenderError::Backend {
                    backend: "render-wgpu-vi-scanout",
                    reason: "the VI cannot directly scan out an 8-bit color target".into(),
                })
            }
            crate::targets::ColorTargetFormat::Rgba16 => ViPixelFormat::Rgba16,
            crate::targets::ColorTargetFormat::Rgba32 => ViPixelFormat::Rgba32,
        };
        if target_format != format {
            return Err(RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!(
                    "GPU RDP color target format {:?} does not match VI format {:?}",
                    target_format, format
                ),
            });
        }
        let target_base = target_key.address().get();
        let origin_bytes = vi_origin.byte_offset();
        let rel_bytes = origin_bytes.checked_sub(target_base).ok_or_else(|| {
            RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!(
                    "VI origin {origin_bytes:#x} precedes GPU color target base {target_base:#x}"
                ),
            }
        })?;
        let bpp = u32::from(format.bytes_per_pixel());
        if !rel_bytes.is_multiple_of(bpp) {
            return Err(RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!(
                    "VI origin offset {rel_bytes:#x} is not aligned to {bpp}-byte pixel stride"
                ),
            });
        }
        let pixel_offset = rel_bytes / bpp;
        let target_pixels = u64::from(target_key.extent().pixels());
        let end_pixel = u64::from(pixel_offset)
            .checked_add(source_dimensions.pixel_count() as u64)
            .ok_or_else(|| RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: "GPU RDP VI pixel footprint overflow".to_string(),
            })?;
        if end_pixel > target_pixels {
            return Err(RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!(
                    "VI source footprint [{pixel_offset}..{end_pixel}) exceeds GPU color target pixel count {target_pixels}"
                ),
            });
        }
        let words_per_pixel = match format {
            ViPixelFormat::Rgba16 => 1u64,
            ViPixelFormat::Rgba32 => 2u64,
        };
        let min_buf_bytes = target_pixels
            .checked_mul(words_per_pixel)
            .and_then(|w| w.checked_mul(4))
            .ok_or_else(|| RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: "GPU RDP color_cov buffer size overflow".to_string(),
            })?;
        if buffer.size() < min_buf_bytes {
            return Err(RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!(
                    "GPU RDP color_cov buffer ({} bytes) is smaller than target footprint ({min_buf_bytes} bytes)",
                    buffer.size()
                ),
            });
        }
        Ok(Self {
            backing: GpuFramebufferBacking::RdpColorCovBuffer {
                buffer,
                pixel_offset: PixelOffset::new(pixel_offset),
            },
            source_dimensions,
            format,
        })
    }

    pub(crate) const fn backing(&self) -> &GpuFramebufferBacking<'a> {
        &self.backing
    }

    pub(crate) const fn source_dimensions(&self) -> ViDimensions {
        self.source_dimensions
    }

    pub(crate) const fn format(&self) -> ViPixelFormat {
        self.format
    }
}

/// Strongly-typed scanout source separating CPU RDRAM from GPU residency.
#[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
pub(crate) enum ViScanoutSource<'a> {
    Cpu(CpuFramebufferSlice<'a>),
    Gpu(GpuFramebufferHandle<'a>),
}

impl ViScanoutSource<'_> {
    pub(crate) const fn format(&self) -> ViPixelFormat {
        match self {
            Self::Cpu(slice) => slice.format,
            Self::Gpu(handle) => handle.format(),
        }
    }
}

/// Explicit readback policy for GPU presentation submits.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
pub(crate) enum ReadbackPolicy {
    /// Strictly GPU-resident: never maps a staging buffer or calls
    /// `device.poll(Wait)`.
    ZeroReadback,
    /// Copies status into a pooled ring buffer and maps asynchronously
    /// without blocking the submitting frame.
    AsyncDeferred,
    /// Synchronous readback for diagnostic, golden-oracle, or immediate
    /// per-draw failure checking.
    SyncDiagnostic,
}

/// Strongly-typed destination for a VI scanout pass.
///
/// The target variant itself fixes the readback semantics: `GpuTexture` is
/// always zero-readback (0 `device.poll(Wait)` stalls), while `CpuRgba8`
/// explicitly requests host RGBA8 bytes, making `ZeroReadback` + `CpuRgba8`
/// unrepresentable at compile time.
#[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
pub(crate) enum PresentTarget<'a> {
    /// Tightly-packed row-major RGBA8 bytes in host memory.
    CpuRgba8(&'a mut Vec<u8>),
    /// Resident GPU `Rgba8Unorm` storage texture view (strictly zero-readback).
    GpuTexture {
        view: &'a wgpu::TextureView,
        dimensions: ViDimensions,
    },
}

/// Complete, validated input to a [`ViScanoutPass`].
pub(crate) struct ViScanoutRequest<'a> {
    pub(crate) source: ViScanoutSource<'a>,
    pub(crate) output_dimensions: ViDimensions,
    pub(crate) filters: ViFilterConfig,
}

/// Which concrete scanout engine produced a [`ViScanoutReceipt`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ViScanoutBackendKind {
    CpuGoldenOracle,
    GpuZeroReadback,
    GpuWithReadback,
}

/// Observable execution receipt returned by [`ViScanoutPass::execute`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViScanoutReceipt {
    pub(crate) output_dimensions: ViDimensions,
    pub(crate) backend: ViScanoutBackendKind,
    pub(crate) sync_wait_count: u32,
}

/// Earned abstraction seam decoupling VI presentation state from concrete
/// CPU/GPU scanout stage implementations.
pub(crate) trait ViScanoutPass {
    fn execute(
        &mut self,
        request: ViScanoutRequest<'_>,
        target: PresentTarget<'_>,
    ) -> Result<ViScanoutReceipt, RenderError>;
}

/// Deterministic CPU golden-oracle implementation of [`ViScanoutPass`].
///
/// Runs the exact reference-verified integer stages (pixel decode, dither
/// restore, silhouette AA, divot median, separable U2.10 bilinear/replicate
/// resampling, integer sqrt gamma, and SplitMix64 gamma dither).
#[derive(Default)]
pub(crate) struct CpuViScanoutPass;

impl ViScanoutPass for CpuViScanoutPass {
    fn execute(
        &mut self,
        request: ViScanoutRequest<'_>,
        target: PresentTarget<'_>,
    ) -> Result<ViScanoutReceipt, RenderError> {
        if request.source.format() != request.filters.format() {
            return Err(RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!(
                    "VI source format {:?} does not match filter config format {:?}",
                    request.source.format(),
                    request.filters.format(),
                ),
            });
        }
        let cpu_source = match request.source {
            ViScanoutSource::Cpu(slice) => slice,
            ViScanoutSource::Gpu(_) => {
                return Err(RenderError::Backend {
                    backend: "render-wgpu-vi-scanout",
                    reason: "CpuViScanoutPass cannot consume a GPU-resident framebuffer handle"
                        .to_string(),
                });
            }
        };
        let out_buf = match target {
            PresentTarget::CpuRgba8(buf) => buf,
            PresentTarget::GpuTexture { .. } => {
                return Err(RenderError::Backend {
                    backend: "render-wgpu-vi-scanout",
                    reason: "CpuViScanoutPass requires PresentTarget::CpuRgba8".to_string(),
                });
            }
        };
        #[cfg(feature = "field-costs")]
        let _cost = fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::Filter);
        let geometry = cpu_source.geometry();
        let filters = request.filters;
        let output_width = request.output_dimensions.width();
        let output_height = request.output_dimensions.height();

        let mut plane =
            SourcePlane::load(geometry, cpu_source.memory, cpu_source.hidden_coverage);
        let dither_enabled = filters.dither_restore() == ViDitherRestore::Enabled;
        let silhouette_aa = filters.silhouette_aa() != ViSilhouetteAa::Disabled;
        let divot_enabled = filters.divot() == ViDivotFilter::Enabled;
        let bilinear_enabled = filters.resampling() == ViResamplingMode::Bilinear;
        let row_stream = !filters.deblur().is_crisp()
            && vi_row_stream_enabled()
            && grouped_vi_dither_enabled()
            && typed_vi_dither_enabled()
            && dither_enabled
            && bilinear_enabled
            && !silhouette_aa
            && !divot_enabled;

        if !filters.deblur().is_crisp() {
            if silhouette_aa {
                let original = plane.rgba8.clone();
                if dither_enabled {
                    plane.restore_dither_from_snapshot(
                        &original,
                        parallel_vi_dither_enabled(),
                        grouped_vi_dither_enabled(),
                    );
                }
                plane.apply_silhouette_aa_from_snapshot(
                    &original,
                    filters.silhouette_aa() == ViSilhouetteAa::Interlaced,
                );
            } else if dither_enabled && !row_stream {
                plane.restore_dither();
            }
            if divot_enabled {
                plane.apply_divot();
            }
        }

        let axes = filters.axes();
        let mut rgba8 = if filters.deblur().is_crisp() {
            replicate(&plane, axes.x, axes.y, output_width, output_height)
        } else if row_stream {
            resample_bilinear_restored_row_stream_with_parallel(
                &plane,
                axes.x,
                axes.y,
                output_width,
                output_height,
                parallel_vi_dither_enabled(),
            )
        } else if bilinear_enabled {
            resample_bilinear(&plane, axes.x, axes.y, output_width, output_height)
        } else {
            replicate(&plane, axes.x, axes.y, output_width, output_height)
        };

        if filters.gamma() == ViGammaMode::SqrtGamma {
            apply_gamma(&mut rgba8);
        }
        if let ViGammaDither::Enabled { noise_seed } = filters.gamma_dither() {
            apply_gamma_dither(&mut rgba8, noise_seed.0);
        }

        *out_buf = rgba8;
        Ok(ViScanoutReceipt {
            output_dimensions: request.output_dimensions,
            backend: ViScanoutBackendKind::CpuGoldenOracle,
            sync_wait_count: 0,
        })
    }
}

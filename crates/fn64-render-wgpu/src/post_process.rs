//! Composable Presentation-only WGSL post-processing chain.
//!
//! All stages here operate exclusively on host presentation textures downstream
//! of guest RDRAM and VI scanout. Toggling any pass or output encoding never
//! alters guest simulation state, RDRAM, or `SimulationStateDigest`.
//!
//! ## Pass ordering
//!
//! 1. **VI de-blur** (`PostPassKind::ViDeblur`, field resolution, optional):
//!    clamped horizontal deconvolution in sRGB-encoded space (matching the N64
//!    VI's gamma-space horizontal resampling); flat areas and hard 1-pixel
//!    edges pass through unchanged.
//! 2. **FXAA** (`PostPassKind::Fxaa`, field resolution, optional):
//!    Lottes 3.11 luma-edge anti-aliasing in linear light.
//! 3. **Viewport resample** (`PostPassKind::Present`, viewport resolution):
//!    exact analytic box filter on minified axes, nearest (`Sharp`) or bilinear
//!    (`Smooth`) on magnified axes, honoring optional integer scaling.
//! 4. **Remaster lighting** (`PostPassKind::RemasterLighting`, viewport
//!    resolution, optional, `Off` by default): subtle screen-space
//!    luminance/edge-aware contact-shadow depth grounding strictly below
//!    highlight thresholds plus a half-resolution separable 9-tap Gaussian soft
//!    highlight bloom (`> 0.82` threshold with smooth quadratic knee), reading
//!    a cached `Rgba16Float` linear intermediate from pass 3.
//! 5. **CRT** (`PostPassKind::Crt`, viewport resolution, optional):
//!    luminance-modulated horizontal scanlines and optional RGB aperture-grille
//!    triad mask (unit average gain across unclipped midtones; SDR highlights
//!    clip at 1.0) plus a subtle corner vignette (`Scanlines`,
//!    `ApertureGrille`), or the `StudioMonitor` preset (Gaussian beam scanlines,
//!    integer-aligned HiDPI aperture grille, bright-only halation, and 2.4->2.2
//!    gamma with 1.06 linear midtone compensation), reading a cached
//!    `Rgba16Float` linear intermediate from pass 3 (or pass 4 when remaster
//!    lighting is on).
//! 6. **Output transfer** (applied by the final active pass — pass 3 when
//!    remaster lighting and CRT are off, pass 4 when remaster lighting is on
//!    without CRT, pass 5 when CRT is on, or the HDR overlay compositor when an
//!    egui overlay is drawn over an HDR swapchain): encodes linear BT.709 into
//!    SDR sRGB, scRGB linear (`Rgba16Float`), extended sRGB, or BT.2100 PQ
//!    (`Rgb10a2Unorm`).
//!
//! ## HDR notes and nonclaims
//!
//! - When an HDR encoding is active, bright game highlights above mid-luminance
//!   smoothly lift up to [`DEFAULT_HDR_PEAK_SCALE`] (1.5× SDR reference white)
//!   while UI overlays composited via [`PostProcessChain::composite_hdr_overlay`]
//!   stay anchored at SDR reference white (`1.0`, or [`DEFAULT_HDR_SDR_WHITE_NITS`]
//!   = 203 nits on BT.2100 PQ).
//! - scRGB linear anchors SDR white at `1.0`, which matches macOS EDR. Windows
//!   DWM treats scRGB `1.0` as 80 nits regardless of the desktop SDR brightness
//!   slider; per-display Windows scRGB white-level scaling is not yet queried.

use crate::device::pass_timing::{GpuPass, GpuPassClock, GpuSection, PassTimer};
use crate::pipeline_timing::PipelineDevice;
use crate::shader_manifest::{
    POST_CRT_WGSL, POST_DEBAND_WGSL, POST_FXAA_WGSL, POST_HDR_OVERLAY_WGSL, POST_PRESENT_WGSL,
    POST_REMASTER_BLOOM_WGSL, POST_REMASTER_LIGHTING_WGSL, POST_VI_DEBLUR_WGSL,
};

/// Default HDR highlight peak multiplier (1.5× SDR reference white) when an
/// HDR surface is active and display headroom is not explicitly supplied.
pub const DEFAULT_HDR_PEAK_SCALE: f32 = 1.5;
/// ITU-R BT.2408 SDR reference diffuse white in nits for BT.2100 PQ encoding.
pub const DEFAULT_HDR_SDR_WHITE_NITS: f32 = 203.0;

/// Sampling used on magnified axes when resizing the field to the viewport.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PresentationDisplayFilter {
    #[default]
    Sharp,
    Smooth,
}

/// Screen-space anti-aliasing stage in the presentation post-processing chain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PresentationAntiAliasing {
    #[default]
    Off,
    Fxaa,
}

/// Optional CRT scanline / aperture-grille / studio-monitor shader stage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PresentationCrtMode {
    #[default]
    Off,
    Scanlines,
    ApertureGrille,
    /// Calibrated broadcast studio-monitor aperture-grille phosphor preset for
    /// crisp 1× authentic presentation on modern HiDPI/OLED displays.
    StudioMonitor,
}

/// Optional presentation-only remaster lighting pass (subtle screen-space
/// contact-shadow grounding + soft highlight bloom). Strictly `Off` by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum RemasterLightingMode {
    /// Disabled (default): zero passes added; bit-identical to baseline.
    #[default]
    Off,
    /// Subtle screen-space contact-shadow depth grounding + soft highlight bloom.
    Subtle,
}

/// HDR swapchain negotiation policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PresentationHdrMode {
    /// Always prefer SDR sRGB surface formatting.
    #[default]
    Off,
    /// Prefer an HDR surface (`Rgba16Float` scRGB linear, `Rgb10a2Unorm`
    /// BT.2100 PQ, or `Rgba16Float` extended sRGB) when advertised by the
    /// surface, falling back honestly to SDR sRGB otherwise.
    Auto,
}

/// Aspect policy for host viewport placement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PresentationFrameShape {
    #[default]
    Original,
    Widescreen,
    Ultrawide,
    Stretch,
}

/// Transfer encoding applied by the final pass to match the swapchain's
/// `TextureFormat` and `SurfaceColorSpace`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum PostOutputEncoding {
    /// Linear light output; hardware `*Srgb` target encodes linear -> sRGB.
    #[default]
    SdrSrgb = 0,
    /// scRGB linear BT.709 (`Rgba16Float` + `ExtendedSrgbLinear`) with smooth
    /// highlight expansion into HDR headroom.
    HdrScRgbLinear = 1,
    /// Extended sRGB OETF over BT.709 (`Rgba16Float` + `ExtendedSrgb`).
    HdrExtendedSrgb = 2,
    /// BT.709 -> BT.2020 + SMPTE ST 2084 PQ OETF (`Rgb10a2Unorm` + `Bt2100Pq`).
    HdrBt2100Pq = 3,
}

/// Resolved presentation surface configuration returned by
/// [`select_surface_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationSurfaceConfig {
    pub format: wgpu::TextureFormat,
    pub color_space: wgpu::SurfaceColorSpace,
    pub output_encoding: PostOutputEncoding,
    pub hdr_active: bool,
}

/// Choose the presentation surface format and color space from the surface's
/// reported capabilities and the player's HDR setting.
///
/// For [`PresentationHdrMode::Off`], prefers an sRGB format (`Srgb`) so linear
/// sampling from the `Rgba8UnormSrgb` staging texture cancels on write.
/// For [`PresentationHdrMode::Auto`], prefers in order:
/// 1. `Rgba16Float` + `ExtendedSrgbLinear` (scRGB linear; native Metal/Vulkan/DX12),
/// 2. `Rgb10a2Unorm` + `Bt2100Pq` (HDR10 PQ),
/// 3. `Rgba16Float` + `ExtendedSrgb` (extended sRGB OETF),
/// falling back to the SDR sRGB selection (`hdr_active = false`) when the
/// surface advertises no HDR capability.
pub fn select_surface_config(
    formats: &[wgpu::TextureFormat],
    format_capabilities: &[wgpu::SurfaceFormatCapabilities],
    hdr_mode: PresentationHdrMode,
) -> Option<PresentationSurfaceConfig> {
    if hdr_mode == PresentationHdrMode::Auto {
        let candidates = [
            (
                wgpu::TextureFormat::Rgba16Float,
                wgpu::SurfaceColorSpaces::EXTENDED_SRGB_LINEAR,
                wgpu::SurfaceColorSpace::ExtendedSrgbLinear,
                PostOutputEncoding::HdrScRgbLinear,
            ),
            (
                wgpu::TextureFormat::Rgb10a2Unorm,
                wgpu::SurfaceColorSpaces::BT2100_PQ,
                wgpu::SurfaceColorSpace::Bt2100Pq,
                PostOutputEncoding::HdrBt2100Pq,
            ),
            (
                wgpu::TextureFormat::Rgba16Float,
                wgpu::SurfaceColorSpaces::EXTENDED_SRGB,
                wgpu::SurfaceColorSpace::ExtendedSrgb,
                PostOutputEncoding::HdrExtendedSrgb,
            ),
        ];
        for (format, required_flag, color_space, output_encoding) in candidates {
            let supported = format_capabilities
                .iter()
                .any(|fc| fc.format == format && fc.color_spaces.contains(required_flag));
            if supported {
                return Some(PresentationSurfaceConfig {
                    format,
                    color_space,
                    output_encoding,
                    hdr_active: true,
                });
            }
        }
    }

    let sdr_format = formats
        .iter()
        .copied()
        .find(|format| format.is_srgb())
        .or_else(|| {
            format_capabilities
                .iter()
                .map(|fc| fc.format)
                .find(|format| format.is_srgb())
        })
        .or_else(|| formats.first().copied())
        .or_else(|| format_capabilities.first().map(|fc| fc.format))?;

    Some(PresentationSurfaceConfig {
        format: sdr_format,
        color_space: wgpu::SurfaceColorSpace::Srgb,
        output_encoding: PostOutputEncoding::SdrSrgb,
        hdr_active: false,
    })
}

/// Physical pixel rectangle inside the presentation surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PresentationViewport {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Derive host composition bounds without consulting VI sample dimensions.
pub fn presentation_viewport(
    surface_size: (u32, u32),
    shape: PresentationFrameShape,
) -> PresentationViewport {
    presentation_viewport_for_config(surface_size, (1, 1), shape, false)
}

/// Derive host composition bounds with optional integer vertical scaling.
///
/// When `integer_scale` is `false`, matches [`presentation_viewport`] exactly.
/// When `integer_scale` is `true`:
/// - For `Original` (4:3) and `Widescreen` (16:9), picks the largest positive
///   integer vertical multiple `k * source_height` whose aspect-correct width
///   fits inside `surface_size`, centering with black matte. If even `1×` does
///   not fit (e.g. a tiny window or 4× enhanced field in a smaller window),
///   falls back cleanly to [`presentation_viewport`] so the viewport never
///   overflows the surface.
/// - For `Stretch`, scales each axis independently by the largest positive
///   integer multiple of `source_size` that fits, falling back to `surface_size`
///   on any axis smaller than `source_size`.
pub fn presentation_viewport_for_config(
    surface_size: (u32, u32),
    source_size: (u32, u32),
    shape: PresentationFrameShape,
    integer_scale: bool,
) -> PresentationViewport {
    presentation_viewport_for_crop(
        surface_size,
        source_size,
        shape,
        integer_scale,
        Default::default(),
    )
}

/// Fit the selected texel rectangle using the original display pixel aspect.
pub fn presentation_viewport_for_crop(
    surface_size: (u32, u32),
    source_size: (u32, u32),
    shape: PresentationFrameShape,
    integer_scale: bool,
    crop: crate::CropSettings,
) -> PresentationViewport {
    let (surface_width, surface_height) = (surface_size.0.max(1), surface_size.1.max(1));
    let (w, h) = (source_size.0.max(1), source_size.1.max(1));
    let [l, t, r, b] = crop.bounds((w, h));
    let (src_width, src_height) = (r - l, b - t);
    if shape == PresentationFrameShape::Stretch {
        if !integer_scale {
            return PresentationViewport {
                x: 0,
                y: 0,
                width: surface_width,
                height: surface_height,
            };
        }
        let width = if surface_width >= src_width {
            (surface_width / src_width) * src_width
        } else {
            surface_width
        };
        let height = if surface_height >= src_height {
            (surface_height / src_height) * src_height
        } else {
            surface_height
        };
        return PresentationViewport {
            x: (surface_width - width) / 2,
            y: (surface_height - height) / 2,
            width: width.max(1),
            height: height.max(1),
        };
    }

    let (n, d) = match shape {
        PresentationFrameShape::Widescreen => (16u64, 9u64),
        PresentationFrameShape::Ultrawide => (21u64, 9u64),
        PresentationFrameShape::Original => (4u64, 3u64),
        PresentationFrameShape::Stretch => unreachable!("handled above"),
    };
    let (n, d) = if crop.mode == crate::SoloScreenCrop::Off {
        (n, d)
    } else {
        (
            n * u64::from(src_width) * u64::from(h),
            d * u64::from(src_height) * u64::from(w),
        )
    };
    if integer_scale {
        let max_k = surface_height / src_height;
        for k in (1..=max_k).rev() {
            let height = k * src_height;
            let width = ((u64::from(height) * n + d / 2) / d) as u32;
            if width <= surface_width && height <= surface_height {
                return PresentationViewport {
                    x: (surface_width - width) / 2,
                    y: (surface_height - height) / 2,
                    width: width.max(1),
                    height: height.max(1),
                };
            }
        }
    }
    let (sw, sh) = (u64::from(surface_width), u64::from(surface_height));
    let (width, height) = if sw * d >= sh * n {
        ((sh * n / d) as u32, surface_height)
    } else {
        (surface_width, (sw * d / n) as u32)
    };
    let height = height.max(1);
    PresentationViewport {
        x: (surface_width - width) / 2,
        y: (surface_height - height) / 2,
        width: width.max(1),
        height,
    }
}

/// Presentation-only post-processing settings consumed by [`PostProcessChain`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PostProcessConfig {
    pub crop: crate::CropSettings,
    pub display_filter: PresentationDisplayFilter,
    pub anti_aliasing: PresentationAntiAliasing,
    pub vi_deblur: bool,
    pub deband: bool,
    pub crt: PresentationCrtMode,
    pub integer_scale: bool,
    pub hdr: PresentationHdrMode,
    pub remaster_lighting: RemasterLightingMode,
}

impl Default for PostProcessConfig {
    fn default() -> Self {
        Self {
            crop: Default::default(),
            display_filter: PresentationDisplayFilter::Sharp,
            anti_aliasing: PresentationAntiAliasing::Off,
            vi_deblur: false,
            deband: false,
            crt: PresentationCrtMode::Off,
            integer_scale: false,
            hdr: PresentationHdrMode::Off,
            remaster_lighting: RemasterLightingMode::Off,
        }
    }
}

/// Ordered stages executed by [`PostProcessChain`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PostPassKind {
    ViDeblur,
    Deband,
    Fxaa,
    Present,
    RemasterLighting,
    Crt,
}

/// Pure pass plan derived from [`PostProcessConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostProcessPlan {
    pub passes: Vec<PostPassKind>,
    pub output_encoding: PostOutputEncoding,
}

impl PostProcessPlan {
    pub fn build(config: PostProcessConfig, output_encoding: PostOutputEncoding) -> Self {
        let mut passes = Vec::with_capacity(5);
        if config.vi_deblur {
            passes.push(PostPassKind::ViDeblur);
        }
        if config.deband {
            passes.push(PostPassKind::Deband);
        }
        if config.anti_aliasing == PresentationAntiAliasing::Fxaa {
            passes.push(PostPassKind::Fxaa);
        }
        passes.push(PostPassKind::Present);
        if config.remaster_lighting != RemasterLightingMode::Off {
            passes.push(PostPassKind::RemasterLighting);
        }
        if config.crt != PresentationCrtMode::Off {
            passes.push(PostPassKind::Crt);
        }
        Self {
            passes,
            output_encoding,
        }
    }
}

/// Effective virtual scanline count for the CRT shader so 2×/4× enhanced
/// fields keep classic CRT scanline visibility rather than aliasing at 1 px.
pub fn effective_crt_scanlines(source_height: u32, viewport_height: u32) -> u32 {
    let mut lines = source_height.max(1);
    let vp_h = viewport_height.max(1);
    while lines > 288 && lines.saturating_mul(3) > vp_h {
        lines = (lines / 2).max(1);
    }
    lines
}

const PRESENT_PARAMS_BYTES: u64 = 32;
const REMASTER_PARAMS_BYTES: u64 = 32;
const CRT_PARAMS_BYTES: u64 = 32;
const HDR_OVERLAY_PARAMS_BYTES: u64 = 16;
const CRT_INTERMEDIATE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// Offscreen sRGB format used to rasterize egui overlays before linear-light
/// HDR composition so `egui-wgpu` always selects its linear-framebuffer shader.
pub const HDR_OVERLAY_TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

#[derive(Debug, Clone, Copy, PartialEq)]
struct PresentUniformKey {
    bounds: [u16; 4],
    viewport: (u32, u32),
    smooth_filter: bool,
    output_encoding: PostOutputEncoding,
    hdr_peak_scale_bits: u32,
    hdr_sdr_white_nits_bits: u32,
}

impl PresentUniformKey {
    fn new(
        viewport: (u32, u32),
        filter: PresentationDisplayFilter,
        output_encoding: PostOutputEncoding,
        hdr_peak_scale: f32,
        hdr_sdr_white_nits: f32,
    ) -> Self {
        Self {
            viewport,
            bounds: [0; 4],
            smooth_filter: filter == PresentationDisplayFilter::Smooth,
            output_encoding,
            hdr_peak_scale_bits: hdr_peak_scale.to_bits(),
            hdr_sdr_white_nits_bits: hdr_sdr_white_nits.to_bits(),
        }
    }

    fn to_bytes(self) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        for (dst, value) in bytes[24..].as_chunks_mut::<2>().0.iter_mut().zip(self.bounds) {
            dst.copy_from_slice(&value.to_le_bytes());
        }
        bytes[0..4].copy_from_slice(&self.viewport.0.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.viewport.1.to_le_bytes());
        bytes[8..12].copy_from_slice(&u32::from(self.smooth_filter).to_le_bytes());
        bytes[12..16].copy_from_slice(&(self.output_encoding as u32).to_le_bytes());
        bytes[16..20].copy_from_slice(&self.hdr_peak_scale_bits.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.hdr_sdr_white_nits_bits.to_le_bytes());
        bytes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RemasterUniformKey {
    viewport: (u32, u32),
    output_encoding: PostOutputEncoding,
    hdr_peak_scale_bits: u32,
    hdr_sdr_white_nits_bits: u32,
}

impl RemasterUniformKey {
    fn new(
        viewport: (u32, u32),
        output_encoding: PostOutputEncoding,
        hdr_peak_scale: f32,
        hdr_sdr_white_nits: f32,
    ) -> Self {
        Self {
            viewport,
            output_encoding,
            hdr_peak_scale_bits: hdr_peak_scale.to_bits(),
            hdr_sdr_white_nits_bits: hdr_sdr_white_nits.to_bits(),
        }
    }

    fn to_bytes(self) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        bytes[0..4].copy_from_slice(&self.viewport.0.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.viewport.1.to_le_bytes());
        bytes[8..12].copy_from_slice(&(self.output_encoding as u32).to_le_bytes());
        bytes[16..20].copy_from_slice(&self.hdr_peak_scale_bits.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.hdr_sdr_white_nits_bits.to_le_bytes());
        bytes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CrtUniformKey {
    viewport: (u32, u32),
    scanlines: u32,
    crt_mode: PresentationCrtMode,
    output_encoding: PostOutputEncoding,
    hdr_peak_scale_bits: u32,
    hdr_sdr_white_nits_bits: u32,
}

impl CrtUniformKey {
    fn new(
        viewport: (u32, u32),
        scanlines: u32,
        crt_mode: PresentationCrtMode,
        output_encoding: PostOutputEncoding,
        hdr_peak_scale: f32,
        hdr_sdr_white_nits: f32,
    ) -> Self {
        Self {
            viewport,
            scanlines,
            crt_mode,
            output_encoding,
            hdr_peak_scale_bits: hdr_peak_scale.to_bits(),
            hdr_sdr_white_nits_bits: hdr_sdr_white_nits.to_bits(),
        }
    }

    fn to_bytes(self) -> [u8; 32] {
        let mode_code: u32 = match self.crt_mode {
            PresentationCrtMode::Off => 0,
            PresentationCrtMode::Scanlines => 1,
            PresentationCrtMode::ApertureGrille => 2,
            PresentationCrtMode::StudioMonitor => 3,
        };
        let mut bytes = [0u8; 32];
        bytes[0..4].copy_from_slice(&self.viewport.0.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.viewport.1.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.scanlines.to_le_bytes());
        bytes[12..16].copy_from_slice(&mode_code.to_le_bytes());
        bytes[16..20].copy_from_slice(&(self.output_encoding as u32).to_le_bytes());
        bytes[20..24].copy_from_slice(&self.hdr_peak_scale_bits.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.hdr_sdr_white_nits_bits.to_le_bytes());
        bytes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HdrOverlayUniformKey {
    output_encoding: PostOutputEncoding,
    hdr_sdr_white_nits_bits: u32,
}

impl HdrOverlayUniformKey {
    fn new(output_encoding: PostOutputEncoding, hdr_sdr_white_nits: f32) -> Self {
        Self {
            output_encoding,
            hdr_sdr_white_nits_bits: hdr_sdr_white_nits.to_bits(),
        }
    }

    fn to_bytes(self) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&(self.output_encoding as u32).to_le_bytes());
        bytes[4..8].copy_from_slice(&self.hdr_sdr_white_nits_bits.to_le_bytes());
        bytes
    }
}

struct FieldPassPipeline {
    format: wgpu::TextureFormat,
    pipeline: wgpu::RenderPipeline,
}

struct FieldIntermediate {
    view: wgpu::TextureView,
    field_input_bg: wgpu::BindGroup,
    present_bind_groups: [wgpu::BindGroup; 2],
    crt_present_bind_groups: [wgpu::BindGroup; 2],
}

struct FieldPingPong {
    extent: wgpu::Extent3d,
    format: wgpu::TextureFormat,
    /// Two field-resolution slots so `ViDeblur -> Fxaa` compose cleanly.
    slots: [Option<FieldIntermediate>; 2],
}

struct RemasterBloomPipelines {
    extract: wgpu::RenderPipeline,
    blur_h: wgpu::RenderPipeline,
    blur_v: wgpu::RenderPipeline,
}

/// The live presentation and a capture can alternate on every submit.
struct TwoSlot<T> {
    current: Option<T>,
    spare: Option<T>,
}

impl<T> TwoSlot<T> {
    fn new() -> Self {
        Self {
            current: None,
            spare: None,
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.current.is_none() && self.spare.is_none()
    }

    fn select(&mut self, matches: impl Fn(&T) -> bool) -> bool {
        if self.current.as_ref().is_some_and(&matches) {
            return true;
        }
        if self.spare.as_ref().is_some_and(matches) {
            std::mem::swap(&mut self.current, &mut self.spare);
            return true;
        }
        false
    }

    fn insert(&mut self, value: T) {
        self.spare = self.current.replace(value);
    }
}

struct RemasterTargets {
    extent: (u32, u32),
    scene_view: wgpu::TextureView,
    scene_field_bg: wgpu::BindGroup,
    bloom_a_view: wgpu::TextureView,
    bloom_a_field_bg: wgpu::BindGroup,
    bloom_b_view: wgpu::TextureView,
    bloom_b_field_bg: wgpu::BindGroup,
    composite_bg: wgpu::BindGroup,
    crt_stage_composite_bg: wgpu::BindGroup,
}

struct CrtViewportTarget {
    extent: (u32, u32),
    view: wgpu::TextureView,
    crt_bind_group: wgpu::BindGroup,
}

struct HdrOverlayTargets {
    extent: (u32, u32),
    scene_view: wgpu::TextureView,
    overlay_view: wgpu::TextureView,
    composite_bg: wgpu::BindGroup,
}

enum OutputPass {
    Present,
    Remaster,
    Crt,
    HdrOverlay,
}

struct OutputPipelines {
    format: wgpu::TextureFormat,
    present: wgpu::RenderPipeline,
    remaster: Option<wgpu::RenderPipeline>,
    crt: Option<wgpu::RenderPipeline>,
    hdr_overlay: Option<wgpu::RenderPipeline>,
}

/// Retained GPU post-processing chain that composes optional field-resolution
/// passes (`ViDeblur`, `Fxaa`), viewport resampling (`Present`), optional CRT
/// scanline/aperture-grille (`Crt`), optional linear-light HDR overlay
/// composition, and SDR/HDR output transfer encoding.
pub struct PostProcessChain {
    device: wgpu::Device,
    queue: wgpu::Queue,
    source: wgpu::Texture,
    source_extent: wgpu::Extent3d,
    crop_pipelines: Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    present_shader: wgpu::ShaderModule,
    present_bgl: wgpu::BindGroupLayout,
    present_pipeline_layout: wgpu::PipelineLayout,
    /// Shared layout for single-texture field passes (`ViDeblur`, `Fxaa`).
    field_bgl: wgpu::BindGroupLayout,
    field_pipeline_layout: wgpu::PipelineLayout,
    source_field_bg: wgpu::BindGroup,
    /// Direct-to-surface parameter buffers (index 0 = Sharp, 1 = Smooth).
    present_params: [(wgpu::Buffer, Option<PresentUniformKey>); 2],
    /// Present-to-CRT-intermediate parameter buffers (index 0 = Sharp, 1 = Smooth).
    crt_stage_present_params: [(wgpu::Buffer, Option<PresentUniformKey>); 2],
    /// Direct source -> Present bind groups (index 0 = Sharp, 1 = Smooth).
    source_present_bgs: [wgpu::BindGroup; 2],
    /// Direct source -> Present-to-CRT-intermediate bind groups.
    source_crt_present_bgs: [wgpu::BindGroup; 2],
    output: OutputPipelines,
    /// Separate output pipelines used for auxiliary formats (e.g. `Rgba8UnormSrgb`
    /// for F2 PNG screenshots or `Rgba16Float` for linear HDR scene staging
    /// when the live swapchain uses another format such as `Rgb10a2Unorm`).
    alt_output: TwoSlot<OutputPipelines>,
    /// Linear-light `Rgba16Float` present pipeline used as input to the
    /// remaster lighting or CRT passes.
    crt_stage_present_pipeline: Option<wgpu::RenderPipeline>,
    vi_deblur: [Option<FieldPassPipeline>; 2],
    fxaa: [Option<FieldPassPipeline>; 2],
    deband: [Option<FieldPassPipeline>; 2],
    field_ping_pong: Option<FieldPingPong>,
    remaster_bloom: Option<RemasterBloomPipelines>,
    remaster_shader: Option<wgpu::ShaderModule>,
    remaster_bgl: Option<wgpu::BindGroupLayout>,
    remaster_pipeline_layout: Option<wgpu::PipelineLayout>,
    remaster_crt_stage_pipeline: Option<wgpu::RenderPipeline>,
    remaster_params: (wgpu::Buffer, Option<RemasterUniformKey>),
    remaster_crt_stage_params: (wgpu::Buffer, Option<RemasterUniformKey>),
    remaster_targets: TwoSlot<RemasterTargets>,
    crt_shader: Option<wgpu::ShaderModule>,
    crt_bgl: Option<wgpu::BindGroupLayout>,
    crt_pipeline_layout: Option<wgpu::PipelineLayout>,
    crt_params: (wgpu::Buffer, Option<CrtUniformKey>),
    crt_target: TwoSlot<CrtViewportTarget>,
    hdr_overlay_shader: Option<wgpu::ShaderModule>,
    hdr_overlay_bgl: Option<wgpu::BindGroupLayout>,
    hdr_overlay_pipeline_layout: Option<wgpu::PipelineLayout>,
    hdr_overlay_params: (wgpu::Buffer, Option<HdrOverlayUniformKey>),
    hdr_overlay_targets: Option<HdrOverlayTargets>,
    hdr_peak_scale: f32,
    hdr_sdr_white_nits: f32,
    pass_clock: Option<GpuPassClock>,
}

impl PostProcessChain {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        source: &wgpu::Texture,
        surface_format: wgpu::TextureFormat,
    ) -> Self {
        let present_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fn64 post-process present shader"),
            source: wgpu::ShaderSource::Wgsl(POST_PRESENT_WGSL.into()),
        });
        let present_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64 post-process present bind group layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(PRESENT_PARAMS_BYTES),
                    },
                    count: None,
                },
            ],
        });
        let present_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("fn64 post-process present pipeline layout"),
                bind_group_layouts: &[Some(&present_bgl)],
                immediate_size: 0,
            });
        let field_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64 post-process field pass bind group layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let field_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("fn64 post-process field pass pipeline layout"),
                bind_group_layouts: &[Some(&field_bgl)],
                immediate_size: 0,
            });
        let source_field_bg = Self::make_single_texture_bg(device, &field_bgl, source);
        let make_present_param_buffers = |label: &str| {
            [
                PresentationDisplayFilter::Sharp,
                PresentationDisplayFilter::Smooth,
            ]
            .map(|filter| {
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: PRESENT_PARAMS_BYTES,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let key = PresentUniformKey::new(
                    (1, 1),
                    filter,
                    PostOutputEncoding::SdrSrgb,
                    DEFAULT_HDR_PEAK_SCALE,
                    DEFAULT_HDR_SDR_WHITE_NITS,
                );
                queue.write_buffer(&buffer, 0, &key.to_bytes());
                (buffer, None)
            })
        };
        let present_params = make_present_param_buffers("fn64 post-process present params");
        let crt_stage_present_params =
            make_present_param_buffers("fn64 post-process crt-stage present params");
        let remaster_params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64 post-process remaster lighting params"),
            size: REMASTER_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let remaster_crt_stage_params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64 post-process remaster crt-stage params"),
            size: REMASTER_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let crt_params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64 post-process crt params"),
            size: CRT_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let hdr_overlay_params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64 post-process hdr overlay params"),
            size: HDR_OVERLAY_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let present = Self::build_present_pipeline(
            device,
            &present_pipeline_layout,
            &present_shader,
            surface_format,
        );
        let source_present_bgs = present_params
            .each_ref()
            .map(|(buffer, _)| Self::make_texture_uniform_bg(device, &present_bgl, buffer, source));
        let source_crt_present_bgs = crt_stage_present_params
            .each_ref()
            .map(|(buffer, _)| Self::make_texture_uniform_bg(device, &present_bgl, buffer, source));
        Self {
            device: device.clone(),
            queue: queue.clone(),
            source: source.clone(),
            source_extent: source.size(),
            crop_pipelines: Vec::new(),
            present_shader,
            present_bgl,
            present_pipeline_layout,
            field_bgl,
            field_pipeline_layout,
            source_field_bg,
            present_params,
            crt_stage_present_params,
            source_present_bgs,
            source_crt_present_bgs,
            output: OutputPipelines {
                format: surface_format,
                present,
                remaster: None,
                crt: None,
                hdr_overlay: None,
            },
            alt_output: TwoSlot::new(),
            crt_stage_present_pipeline: None,
            vi_deblur: [None, None],
            fxaa: [None, None],
            deband: [None, None],
            field_ping_pong: None,
            remaster_bloom: None,
            remaster_shader: None,
            remaster_bgl: None,
            remaster_pipeline_layout: None,
            remaster_crt_stage_pipeline: None,
            remaster_params: (remaster_params_buffer, None),
            remaster_crt_stage_params: (remaster_crt_stage_params_buffer, None),
            remaster_targets: TwoSlot::new(),
            crt_shader: None,
            crt_bgl: None,
            crt_pipeline_layout: None,
            crt_params: (crt_params_buffer, None),
            crt_target: TwoSlot::new(),
            hdr_overlay_shader: None,
            hdr_overlay_bgl: None,
            hdr_overlay_pipeline_layout: None,
            hdr_overlay_params: (hdr_overlay_params_buffer, None),
            hdr_overlay_targets: None,
            hdr_peak_scale: DEFAULT_HDR_PEAK_SCALE,
            hdr_sdr_white_nits: DEFAULT_HDR_SDR_WHITE_NITS,
            pass_clock: GpuPassClock::from_trace(device, queue),
        }
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn set_pass_clock(&mut self, clock: Option<GpuPassClock>) {
        self.pass_clock = clock;
    }

    pub fn surface_format(&self) -> wgpu::TextureFormat {
        self.output.format
    }

    /// Update the HDR peak highlight multiplier (clamped to `[1.0, 4.0]`).
    pub fn set_hdr_peak_scale(&mut self, peak_scale: f32) {
        if peak_scale.is_finite() {
            self.hdr_peak_scale = peak_scale.clamp(1.0, 4.0);
        }
    }

    /// Rebuild final-stage pipelines when the swapchain format changes (e.g.
    /// toggling HDR live).
    pub fn set_surface_format(&mut self, surface_format: wgpu::TextureFormat) {
        if self.output.format == surface_format {
            return;
        }
        let present = Self::build_present_pipeline(
            &self.device,
            &self.present_pipeline_layout,
            &self.present_shader,
            surface_format,
        );
        self.output = OutputPipelines {
            format: surface_format,
            present,
            remaster: None,
            crt: None,
            hdr_overlay: None,
        };
    }

    /// Replace the sampled source texture when the presenter reallocates its
    /// staging texture.
    pub fn set_source_texture(&mut self, source: &wgpu::Texture) {
        if source == &self.source {
            return;
        }
        let extent = source.size();
        self.source = source.clone();
        self.source_extent = extent;
        self.source_field_bg = Self::make_single_texture_bg(&self.device, &self.field_bgl, source);
        self.source_present_bgs = self.present_params.each_ref().map(|(buffer, _)| {
            Self::make_texture_uniform_bg(&self.device, &self.present_bgl, buffer, source)
        });
        self.source_crt_present_bgs =
            self.crt_stage_present_params.each_ref().map(|(buffer, _)| {
                Self::make_texture_uniform_bg(&self.device, &self.present_bgl, buffer, source)
            });
        // Retire field ping-pong textures so an A -> B -> A extent cycle never
        // reads a retired texture or mismatched format.
        self.field_ping_pong = None;
    }

    /// Prewarm every presentation and post-process render pipeline required by
    /// `config` and `output_encoding` at session startup so first-frame and
    /// first-menu transitions never stutter on lazy pipeline creation.
    pub fn prewarm_pipelines(
        &mut self,
        config: PostProcessConfig,
        output_encoding: PostOutputEncoding,
        surface_size: (u32, u32),
    ) {
        let format = self.output.format;
        self.prewarm_pipelines_for_format(config, output_encoding, format, surface_size);
        if output_encoding != PostOutputEncoding::SdrSrgb {
            let extent = (surface_size.0.max(1), surface_size.1.max(1));
            self.ensure_hdr_overlay_resources(extent, format);
            self.prewarm_pipelines_for_format(
                config,
                PostOutputEncoding::HdrScRgbLinear,
                wgpu::TextureFormat::Rgba16Float,
                extent,
            );
        }
    }

    fn prewarm_pipelines_for_format(
        &mut self,
        config: PostProcessConfig,
        output_encoding: PostOutputEncoding,
        target_format: wgpu::TextureFormat,
        surface_size: (u32, u32),
    ) {
        let plan = PostProcessPlan::build(config, output_encoding);
        let has_remaster = plan.passes.contains(&PostPassKind::RemasterLighting);
        let has_crt = plan.passes.contains(&PostPassKind::Crt);
        let present_to_intermediate = has_remaster || has_crt;
        let cropped = config.crop.mode != crate::SoloScreenCrop::Off;
        let field_format = self.source.format();
        let extent = (surface_size.0.max(1), surface_size.1.max(1));

        if cropped {
            let crop_format = if present_to_intermediate {
                CRT_INTERMEDIATE_FORMAT
            } else {
                target_format
            };
            let _ = self.crop_pipeline(crop_format);
        }
        for pass_kind in plan.passes {
            match pass_kind {
                PostPassKind::ViDeblur => {
                    self.ensure_field_pass_pipeline(FieldPassKind::ViDeblur, field_format, cropped);
                }
                PostPassKind::Deband => {
                    self.ensure_field_pass_pipeline(FieldPassKind::Deband, field_format, cropped);
                }
                PostPassKind::Fxaa => {
                    self.ensure_field_pass_pipeline(FieldPassKind::Fxaa, field_format, cropped);
                }
                PostPassKind::Present => {
                    if !present_to_intermediate {
                        self.ensure_output_pipelines(target_format, OutputPass::Present);
                    }
                }
                PostPassKind::RemasterLighting => {
                    self.ensure_remaster_resources(extent, target_format, has_crt);
                }
                PostPassKind::Crt => {
                    self.ensure_crt_resources(extent, target_format);
                }
            }
        }
    }

    /// Encode the composed post-processing chain into `target`, which has
    /// format `self.surface_format()`.
    ///
    /// Contract: uniform buffers are updated via `queue.write_buffer`, so callers
    /// must submit at most one `encode` / `encode_for_format` per command-buffer
    /// submission (one frame per `queue.submit`).
    pub fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        viewport: PresentationViewport,
        config: PostProcessConfig,
        output_encoding: PostOutputEncoding,
    ) {
        let format = self.output.format;
        self.encode_for_format(encoder, target, format, viewport, config, output_encoding);
    }

    /// Encode the composed post-processing chain into a cached surface-sized
    /// linear BT.709 `Rgba16Float` scene texture (applying HDR highlight lift),
    /// returning the cached `Rgba8UnormSrgb` offscreen overlay view for egui
    /// to render into (`LoadOp::Clear(TRANSPARENT)`). Follow with
    /// [`Self::composite_hdr_overlay`] in the same command encoder to blend
    /// the UI in linear light and apply the negotiated HDR transfer encoding.
    pub fn encode_hdr_scene(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        surface_size: (u32, u32),
        viewport: PresentationViewport,
        config: PostProcessConfig,
    ) -> wgpu::TextureView {
        let extent = (surface_size.0.max(1), surface_size.1.max(1));
        self.ensure_hdr_overlay_resources(extent, self.output.format);
        let scene_view = self
            .hdr_overlay_targets
            .as_ref()
            .expect("hdr_overlay_targets ensured")
            .scene_view
            .clone();
        let overlay_view = self
            .hdr_overlay_targets
            .as_ref()
            .expect("hdr_overlay_targets ensured")
            .overlay_view
            .clone();
        self.encode_for_format(
            encoder,
            &scene_view,
            wgpu::TextureFormat::Rgba16Float,
            viewport,
            config,
            PostOutputEncoding::HdrScRgbLinear,
        );
        overlay_view
    }

    /// Composite the linear HDR game scene produced by [`Self::encode_hdr_scene`]
    /// with the sRGB egui overlay rendered into the returned overlay view, then
    /// encode into `target` (`self.surface_format()`) using `output_encoding`.
    pub fn composite_hdr_overlay(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        output_encoding: PostOutputEncoding,
    ) {
        let format = self.output.format;
        self.composite_hdr_overlay_for_format(encoder, target, format, output_encoding);
    }

    /// Composite the linear HDR game scene and sRGB overlay into an arbitrary
    /// target format.
    pub fn composite_hdr_overlay_for_format(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        target_format: wgpu::TextureFormat,
        output_encoding: PostOutputEncoding,
    ) {
        let extent = self
            .hdr_overlay_targets
            .as_ref()
            .expect("encode_hdr_scene must run before composite_hdr_overlay")
            .extent;
        self.ensure_hdr_overlay_resources(extent, target_format);
        let key = HdrOverlayUniformKey::new(output_encoding, self.hdr_sdr_white_nits);
        if self.hdr_overlay_params.1 != Some(key) {
            self.queue
                .write_buffer(&self.hdr_overlay_params.0, 0, &key.to_bytes());
            self.hdr_overlay_params.1 = Some(key);
        }
        let composite_bg = self
            .hdr_overlay_targets
            .as_ref()
            .expect("hdr_overlay_targets ensured")
            .composite_bg
            .clone();
        let pipeline = self.output_hdr_overlay_pipeline(target_format);
        let mut timer = PassTimer::begin(self.pass_clock.as_ref(), GpuSection::HdrComposite);
        let samples = timer.pass(GpuPass::HdrOverlay);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fn64 post-process hdr overlay composite pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: samples.render(),
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &composite_bg, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        timer.finish(encoder);
    }

    /// Encode the composed post-processing chain into an arbitrary color target
    /// format (e.g. `Rgba8UnormSrgb` for F2 PNG screenshots even when the live
    /// swapchain is `Rgba16Float` HDR). Replay and live rendering share two cached
    /// auxiliary formats and two viewport extents per effect. Disabling an
    /// effect releases both of its intermediate target sets on this encode.
    pub fn encode_for_format(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        target_format: wgpu::TextureFormat,
        viewport: PresentationViewport,
        config: PostProcessConfig,
        output_encoding: PostOutputEncoding,
    ) {
        let plan = PostProcessPlan::build(config, output_encoding);
        let has_remaster = plan.passes.contains(&PostPassKind::RemasterLighting);
        let has_crt = plan.passes.contains(&PostPassKind::Crt);
        if !has_remaster {
            // Release full-viewport and half-res `Rgba16Float` remaster targets
            // immediately whenever remaster lighting is Off.
            self.remaster_targets = TwoSlot::new();
        }
        if !has_crt {
            self.crt_target = TwoSlot::new();
        }
        let present_to_intermediate = has_remaster || has_crt;
        let filter_slot = usize::from(config.display_filter == PresentationDisplayFilter::Smooth);
        let vp_w = viewport.width.max(1);
        let vp_h = viewport.height.max(1);
        let mut current_slot: Option<usize> = None;
        let mut key = PresentUniformKey::new(
            (vp_w, vp_h),
            config.display_filter,
            if present_to_intermediate {
                PostOutputEncoding::SdrSrgb
            } else {
                plan.output_encoding
            },
            if present_to_intermediate { 1.0 } else { self.hdr_peak_scale },
            self.hdr_sdr_white_nits,
        );
        let mut scan_height = self.source_extent.height;
        let mut crop_pipeline = None;
        if config.crop.mode != crate::SoloScreenCrop::Off {
            let bounds = config
                .crop
                .bounds((self.source_extent.width, self.source_extent.height));
            scan_height = bounds[3] - bounds[1];
            // Reuse the original uniform padding. Host texture limits fit in 16 bits.
            key.bounds = bounds
                .map(|edge| u16::try_from(edge).expect("crop exceeds 16-bit texture coordinates"));
            let format = if present_to_intermediate {
                wgpu::TextureFormat::Rgba16Float
            } else {
                target_format
            };
            crop_pipeline = Some(self.crop_pipeline(format));
        }

        let (buffer, written) = if present_to_intermediate {
            &mut self.crt_stage_present_params[filter_slot]
        } else {
            &mut self.present_params[filter_slot]
        };
        if *written != Some(key) {
            self.queue.write_buffer(buffer, 0, &key.to_bytes());
            *written = Some(key);
        }
        let crop_inputs = crop_pipeline.as_ref().map(|_| (filter_slot, present_to_intermediate));
        let mut timer = PassTimer::begin(self.pass_clock.as_ref(), GpuSection::PostProcess);
        for pass_kind in plan.passes {
            match pass_kind {
                PostPassKind::ViDeblur => {
                    current_slot = Some(self.run_field_pass(
                        encoder,
                        &mut timer,
                        FieldPassKind::ViDeblur,
                        current_slot,
                        crop_inputs,
                    ));
                }
                PostPassKind::Deband => {
                    current_slot = Some(self.run_field_pass(
                        encoder,
                        &mut timer,
                        FieldPassKind::Deband,
                        current_slot,
                        crop_inputs,
                    ));
                }
                PostPassKind::Fxaa => {
                    current_slot = Some(self.run_field_pass(
                        encoder,
                        &mut timer,
                        FieldPassKind::Fxaa,
                        current_slot,
                        crop_inputs,
                    ));
                }
                PostPassKind::Present if !present_to_intermediate => {
                    // Direct path: Present writes straight to `target` with `plan.output_encoding`.
                    let present_bg = self.field_output_present_bg(current_slot, filter_slot, false);
                    self.ensure_output_pipelines(target_format, OutputPass::Present);
                    let pipeline = crop_pipeline
                        .as_ref()
                        .unwrap_or_else(|| self.output_present_pipeline(target_format));
                    let samples = timer.pass(GpuPass::Present);
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("fn64 post-process present pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: target,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: samples.render(),
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, &present_bg, &[]);
                    pass.set_viewport(
                        viewport.x as f32,
                        viewport.y as f32,
                        vp_w as f32,
                        vp_h as f32,
                        0.0,
                        1.0,
                    );
                    pass.set_scissor_rect(viewport.x, viewport.y, vp_w, vp_h);
                    pass.draw(0..3, 0..1);
                }
                PostPassKind::Present => {
                    // Intermediate path stage 1: Present resamples into cached linear
                    // `Rgba16Float` viewport intermediate for `RemasterLighting` or `Crt`.
                    let stage_view = if has_remaster {
                        self.ensure_remaster_resources((vp_w, vp_h), target_format, has_crt);
                        self.remaster_targets
                            .current
                            .as_ref()
                            .expect("remaster_targets ensured")
                            .scene_view
                            .clone()
                    } else {
                        self.ensure_crt_resources((vp_w, vp_h), target_format);
                        self.crt_target
                            .current
                            .as_ref()
                            .expect("crt_target ensured")
                            .view
                            .clone()
                    };
                    let present_bg = self.field_output_present_bg(current_slot, filter_slot, true);
                    let crt_stage_pipeline = crop_pipeline
                        .as_ref()
                        .or(self.crt_stage_present_pipeline.as_ref())
                        .expect("crt_stage_present_pipeline ensured");
                    let samples = timer.pass(GpuPass::PresentToIntermediate);
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("fn64 post-process present-to-intermediate pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &stage_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: samples.render(),
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(crt_stage_pipeline);
                    pass.set_bind_group(0, &present_bg, &[]);
                    pass.draw(0..3, 0..1);
                }
                PostPassKind::RemasterLighting => {
                    self.ensure_remaster_resources((vp_w, vp_h), target_format, has_crt);
                    if has_crt {
                        self.ensure_crt_resources((vp_w, vp_h), target_format);
                    }
                    let targets = self
                        .remaster_targets
                        .current
                        .as_ref()
                        .expect("remaster_targets ensured");
                    let bloom_pipelines = self
                        .remaster_bloom
                        .as_ref()
                        .expect("remaster_bloom pipelines ensured");
                    let scene_field_bg = targets.scene_field_bg.clone();
                    let bloom_a_view = targets.bloom_a_view.clone();
                    let bloom_a_field_bg = targets.bloom_a_field_bg.clone();
                    let bloom_b_view = targets.bloom_b_view.clone();
                    let bloom_b_field_bg = targets.bloom_b_field_bg.clone();
                    let composite_bg = if has_crt {
                        targets.crt_stage_composite_bg.clone()
                    } else {
                        targets.composite_bg.clone()
                    };

                    // 1) Half-res bright-pass extract (`scene` -> `bloom_a`)
                    {
                        let samples = timer.pass(GpuPass::BloomExtract);
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("fn64 post-process remaster bloom extract pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &bloom_a_view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: samples.render(),
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(&bloom_pipelines.extract);
                        pass.set_bind_group(0, &scene_field_bg, &[]);
                        pass.draw(0..3, 0..1);
                    }
                    // 2) Separable horizontal Gaussian blur (`bloom_a` -> `bloom_b`)
                    {
                        let samples = timer.pass(GpuPass::BloomBlurH);
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("fn64 post-process remaster bloom blur-h pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &bloom_b_view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: samples.render(),
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(&bloom_pipelines.blur_h);
                        pass.set_bind_group(0, &bloom_a_field_bg, &[]);
                        pass.draw(0..3, 0..1);
                    }
                    // 3) Separable vertical Gaussian blur (`bloom_b` -> `bloom_a`)
                    {
                        let samples = timer.pass(GpuPass::BloomBlurV);
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("fn64 post-process remaster bloom blur-v pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &bloom_a_view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: samples.render(),
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(&bloom_pipelines.blur_v);
                        pass.set_bind_group(0, &bloom_b_field_bg, &[]);
                        pass.draw(0..3, 0..1);
                    }

                    // 4) Contact-shadow grounding + soft bloom composite
                    if has_crt {
                        let key = RemasterUniformKey::new(
                            (vp_w, vp_h),
                            PostOutputEncoding::SdrSrgb,
                            1.0,
                            self.hdr_sdr_white_nits,
                        );
                        if self.remaster_crt_stage_params.1 != Some(key) {
                            self.queue.write_buffer(
                                &self.remaster_crt_stage_params.0,
                                0,
                                &key.to_bytes(),
                            );
                            self.remaster_crt_stage_params.1 = Some(key);
                        }
                        let crt_view = self
                            .crt_target
                            .current
                            .as_ref()
                            .expect("crt_target ensured")
                            .view
                            .clone();
                        let pipeline = self
                            .remaster_crt_stage_pipeline
                            .as_ref()
                            .expect("remaster_crt_stage_pipeline ensured");
                        let samples = timer.pass(GpuPass::Remaster);
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("fn64 post-process remaster-to-crt pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &crt_view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: samples.render(),
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(pipeline);
                        pass.set_bind_group(0, &composite_bg, &[]);
                        pass.draw(0..3, 0..1);
                    } else {
                        let key = RemasterUniformKey::new(
                            (vp_w, vp_h),
                            plan.output_encoding,
                            self.hdr_peak_scale,
                            self.hdr_sdr_white_nits,
                        );
                        if self.remaster_params.1 != Some(key) {
                            self.queue
                                .write_buffer(&self.remaster_params.0, 0, &key.to_bytes());
                            self.remaster_params.1 = Some(key);
                        }
                        let pipeline = self.output_remaster_pipeline(target_format);
                        let samples = timer.pass(GpuPass::Remaster);
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("fn64 post-process remaster lighting pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: target,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: samples.render(),
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(pipeline);
                        pass.set_bind_group(0, &composite_bg, &[]);
                        pass.set_viewport(
                            viewport.x as f32,
                            viewport.y as f32,
                            vp_w as f32,
                            vp_h as f32,
                            0.0,
                            1.0,
                        );
                        pass.set_scissor_rect(viewport.x, viewport.y, vp_w, vp_h);
                        pass.draw(0..3, 0..1);
                    }
                }
                PostPassKind::Crt => {
                    let scanlines = effective_crt_scanlines(scan_height, vp_h);
                    let crt_key = CrtUniformKey::new(
                        (vp_w, vp_h),
                        scanlines,
                        config.crt,
                        plan.output_encoding,
                        self.hdr_peak_scale,
                        self.hdr_sdr_white_nits,
                    );
                    if self.crt_params.1 != Some(crt_key) {
                        self.queue
                            .write_buffer(&self.crt_params.0, 0, &crt_key.to_bytes());
                        self.crt_params.1 = Some(crt_key);
                    }
                    let crt_bg = self
                        .crt_target
                        .current
                        .as_ref()
                        .expect("crt_target ensured")
                        .crt_bind_group
                        .clone();
                    let crt_pipeline = self.output_crt_pipeline(target_format);
                    let samples = timer.pass(GpuPass::Crt);
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("fn64 post-process crt pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: target,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: samples.render(),
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(crt_pipeline);
                    pass.set_bind_group(0, &crt_bg, &[]);
                    pass.set_viewport(
                        viewport.x as f32,
                        viewport.y as f32,
                        vp_w as f32,
                        vp_h as f32,
                        0.0,
                        1.0,
                    );
                    pass.set_scissor_rect(viewport.x, viewport.y, vp_w, vp_h);
                    pass.draw(0..3, 0..1);
                }
            }
        }
        timer.finish(encoder);
    }

    fn field_output_present_bg(
        &self,
        slot: Option<usize>,
        filter_slot: usize,
        for_crt: bool,
    ) -> wgpu::BindGroup {
        match slot {
            None => {
                if for_crt {
                    self.source_crt_present_bgs[filter_slot].clone()
                } else {
                    self.source_present_bgs[filter_slot].clone()
                }
            }
            Some(idx) => {
                let intermediate = self
                    .field_ping_pong
                    .as_ref()
                    .expect("ping-pong allocated for field pass")
                    .slots[idx]
                    .as_ref()
                    .expect("slot populated by field pass");
                if for_crt {
                    intermediate.crt_present_bind_groups[filter_slot].clone()
                } else {
                    intermediate.present_bind_groups[filter_slot].clone()
                }
            }
        }
    }

    fn run_field_pass(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        timer: &mut PassTimer,
        kind: FieldPassKind,
        input_slot: Option<usize>,
        crop_inputs: Option<(usize, bool)>,
    ) -> usize {
        let output_slot = match input_slot {
            None => 0,
            Some(0) => 1,
            Some(_) => 0,
        };
        let format = self.source.format();
        let extent = self.source_extent;

        let cropped = crop_inputs.is_some();
        self.ensure_field_pass_pipeline(kind, format, cropped);
        self.ensure_field_ping_pong_slot(extent, format, output_slot);

        let input_bg = match input_slot {
            None => &self.source_field_bg,
            Some(idx) => {
                &self
                    .field_ping_pong
                    .as_ref()
                    .expect("ping-pong exists")
                    .slots[idx]
                    .as_ref()
                    .expect("input slot exists")
                    .field_input_bg
            }
        };
        let crop_bg =
            crop_inputs.map(|(filter, crt)| self.field_output_present_bg(input_slot, filter, crt));
        let input_bg = crop_bg.as_ref().unwrap_or(input_bg);
        let pass_pipeline = match kind {
            FieldPassKind::ViDeblur => self.vi_deblur[usize::from(cropped)]
                .as_ref()
                .expect("vi_deblur pipeline"),
            FieldPassKind::Fxaa => self.fxaa[usize::from(cropped)]
                .as_ref()
                .expect("fxaa pipeline"),
            FieldPassKind::Deband => self.deband[usize::from(cropped)]
                .as_ref()
                .expect("deband pipeline"),
        };
        let output_view = &self
            .field_ping_pong
            .as_ref()
            .expect("ping-pong exists")
            .slots[output_slot]
            .as_ref()
            .expect("output slot exists")
            .view;

        let samples = timer.pass(kind.gpu_pass());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(kind.pass_label()),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: output_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: samples.render(),
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&pass_pipeline.pipeline);
        pass.set_bind_group(0, input_bg, &[]);
        pass.draw(0..3, 0..1);
        output_slot
    }

    fn ensure_field_pass_pipeline(
        &mut self,
        kind: FieldPassKind,
        format: wgpu::TextureFormat,
        cropped: bool,
    ) {
        let slot = match kind {
            FieldPassKind::ViDeblur => &mut self.vi_deblur[usize::from(cropped)],
            FieldPassKind::Fxaa => &mut self.fxaa[usize::from(cropped)],
            FieldPassKind::Deband => &mut self.deband[usize::from(cropped)],
        };
        if slot.as_ref().is_some_and(|p| p.format == format) {
            return;
        }
        let shader = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(kind.shader_label()),
                source: wgpu::ShaderSource::Wgsl(kind.wgsl().into()),
            });
        let pipeline = self
            .device
            .recorded_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(kind.pipeline_label()),
                layout: Some(if cropped {
                    &self.present_pipeline_layout
                } else {
                    &self.field_pipeline_layout
                }),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(if cropped { "fs_crop" } else { "fs_main" }),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            });
        *slot = Some(FieldPassPipeline { format, pipeline });
    }

    fn ensure_field_ping_pong_slot(
        &mut self,
        extent: wgpu::Extent3d,
        format: wgpu::TextureFormat,
        slot_index: usize,
    ) {
        let rebuild = self
            .field_ping_pong
            .as_ref()
            .is_none_or(|pp| pp.extent != extent || pp.format != format);
        if rebuild {
            self.field_ping_pong = Some(FieldPingPong {
                extent,
                format,
                slots: [None, None],
            });
        }
        let pp = self.field_ping_pong.as_mut().expect("ping-pong ensured");
        if pp.slots[slot_index].is_some() {
            return;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64 post-process field intermediate"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let field_input_bg =
            Self::make_single_texture_bg(&self.device, &self.field_bgl, &texture);
        let present_bind_groups = self.present_params.each_ref().map(|(buffer, _)| {
            Self::make_texture_uniform_bg(&self.device, &self.present_bgl, buffer, &texture)
        });
        let crt_present_bind_groups =
            self.crt_stage_present_params.each_ref().map(|(buffer, _)| {
                Self::make_texture_uniform_bg(&self.device, &self.present_bgl, buffer, &texture)
            });
        pp.slots[slot_index] = Some(FieldIntermediate {
            view,
            field_input_bg,
            present_bind_groups,
            crt_present_bind_groups,
        });
    }

    fn ensure_remaster_resources(
        &mut self,
        extent: (u32, u32),
        target_format: wgpu::TextureFormat,
        for_crt: bool,
    ) {
        if self.crt_stage_present_pipeline.is_none() {
            self.crt_stage_present_pipeline = Some(Self::build_present_pipeline(
                &self.device,
                &self.present_pipeline_layout,
                &self.present_shader,
                CRT_INTERMEDIATE_FORMAT,
            ));
        }
        if self.remaster_bloom.is_none() {
            let bloom_shader = self
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("fn64 post-process remaster bloom shader"),
                    source: wgpu::ShaderSource::Wgsl(POST_REMASTER_BLOOM_WGSL.into()),
                });
            let build_bloom = |label: &str, entry_point: &str| {
                self.device
                    .recorded_render_pipeline(&wgpu::RenderPipelineDescriptor {
                        label: Some(label),
                        layout: Some(&self.field_pipeline_layout),
                        vertex: wgpu::VertexState {
                            module: &bloom_shader,
                            entry_point: Some("vs_main"),
                            compilation_options: wgpu::PipelineCompilationOptions::default(),
                            buffers: &[],
                        },
                        primitive: wgpu::PrimitiveState::default(),
                        depth_stencil: None,
                        multisample: wgpu::MultisampleState::default(),
                        fragment: Some(wgpu::FragmentState {
                            module: &bloom_shader,
                            entry_point: Some(entry_point),
                            compilation_options: wgpu::PipelineCompilationOptions::default(),
                            targets: &[Some(wgpu::ColorTargetState {
                                format: CRT_INTERMEDIATE_FORMAT,
                                blend: None,
                                write_mask: wgpu::ColorWrites::ALL,
                            })],
                        }),
                        multiview_mask: None,
                        cache: None,
                    })
            };
            self.remaster_bloom = Some(RemasterBloomPipelines {
                extract: build_bloom(
                    "fn64 post-process remaster bloom extract pipeline",
                    "fs_bloom_extract",
                ),
                blur_h: build_bloom(
                    "fn64 post-process remaster bloom blur-h pipeline",
                    "fs_bloom_blur_h",
                ),
                blur_v: build_bloom(
                    "fn64 post-process remaster bloom blur-v pipeline",
                    "fs_bloom_blur_v",
                ),
            });
        }
        if self.remaster_shader.is_none() {
            let shader = self
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("fn64 post-process remaster lighting shader"),
                    source: wgpu::ShaderSource::Wgsl(POST_REMASTER_LIGHTING_WGSL.into()),
                });
            let bgl = self
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("fn64 post-process remaster lighting bind group layout"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: wgpu::BufferSize::new(REMASTER_PARAMS_BYTES),
                            },
                            count: None,
                        },
                    ],
                });
            let layout = self
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("fn64 post-process remaster lighting pipeline layout"),
                    bind_group_layouts: &[Some(&bgl)],
                    immediate_size: 0,
                });
            self.remaster_shader = Some(shader);
            self.remaster_bgl = Some(bgl);
            self.remaster_pipeline_layout = Some(layout);
        }
        if for_crt {
            if self.remaster_crt_stage_pipeline.is_none() {
                self.remaster_crt_stage_pipeline = Some(Self::build_fullscreen_pipeline(
                    &self.device,
                    "fn64 post-process remaster-to-crt pipeline",
                    self.remaster_pipeline_layout
                        .as_ref()
                        .expect("remaster layout"),
                    self.remaster_shader.as_ref().expect("remaster shader"),
                    CRT_INTERMEDIATE_FORMAT,
                ));
            }
        } else {
            self.ensure_output_pipelines(target_format, OutputPass::Remaster);
        }

        if self
            .remaster_targets
            .select(|target| target.extent == extent)
        {
            return;
        }
        let full_size = wgpu::Extent3d {
            width: extent.0.max(1),
            height: extent.1.max(1),
            depth_or_array_layers: 1,
        };
        let half_size = wgpu::Extent3d {
            width: extent.0.div_ceil(2).max(1),
            height: extent.1.div_ceil(2).max(1),
            depth_or_array_layers: 1,
        };
        let make_linear_tex = |label: &str, size: wgpu::Extent3d| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: CRT_INTERMEDIATE_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let scene_tex = make_linear_tex("fn64 post-process remaster scene intermediate", full_size);
        let bloom_a_tex = make_linear_tex("fn64 post-process remaster bloom-a", half_size);
        let bloom_b_tex = make_linear_tex("fn64 post-process remaster bloom-b", half_size);

        let scene_view = scene_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let bloom_a_view = bloom_a_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let bloom_b_view = bloom_b_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let scene_field_bg =
            Self::make_single_texture_bg(&self.device, &self.field_bgl, &scene_tex);
        let bloom_a_field_bg =
            Self::make_single_texture_bg(&self.device, &self.field_bgl, &bloom_a_tex);
        let bloom_b_field_bg =
            Self::make_single_texture_bg(&self.device, &self.field_bgl, &bloom_b_tex);

        let remaster_bgl = self.remaster_bgl.as_ref().expect("remaster_bgl ensured");
        let make_composite_bg = |label: &str, params: &wgpu::Buffer| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: remaster_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&scene_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&bloom_a_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: params.as_entire_binding(),
                    },
                ],
            })
        };
        let composite_bg = make_composite_bg(
            "fn64 post-process remaster composite bind group",
            &self.remaster_params.0,
        );
        let crt_stage_composite_bg = make_composite_bg(
            "fn64 post-process remaster crt-stage composite bind group",
            &self.remaster_crt_stage_params.0,
        );

        self.remaster_targets.insert(RemasterTargets {
            extent,
            scene_view,
            scene_field_bg,
            bloom_a_view,
            bloom_a_field_bg,
            bloom_b_view,
            bloom_b_field_bg,
            composite_bg,
            crt_stage_composite_bg,
        });
    }

    fn ensure_crt_resources(&mut self, extent: (u32, u32), target_format: wgpu::TextureFormat) {
        if self.crt_stage_present_pipeline.is_none() {
            self.crt_stage_present_pipeline = Some(Self::build_present_pipeline(
                &self.device,
                &self.present_pipeline_layout,
                &self.present_shader,
                CRT_INTERMEDIATE_FORMAT,
            ));
        }
        if self.crt_shader.is_none() {
            let shader = self
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("fn64 post-process crt shader"),
                    source: wgpu::ShaderSource::Wgsl(POST_CRT_WGSL.into()),
                });
            let bgl = self
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("fn64 post-process crt bind group layout"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: wgpu::BufferSize::new(CRT_PARAMS_BYTES),
                            },
                            count: None,
                        },
                    ],
                });
            let layout = self
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("fn64 post-process crt pipeline layout"),
                    bind_group_layouts: &[Some(&bgl)],
                    immediate_size: 0,
                });
            self.crt_shader = Some(shader);
            self.crt_bgl = Some(bgl);
            self.crt_pipeline_layout = Some(layout);
        }
        self.ensure_output_pipelines(target_format, OutputPass::Crt);

        if self.crt_target.select(|target| target.extent == extent) {
            return;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64 post-process crt intermediate"),
            size: wgpu::Extent3d {
                width: extent.0.max(1),
                height: extent.1.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: CRT_INTERMEDIATE_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let crt_bgl = self.crt_bgl.as_ref().expect("crt_bgl ensured");
        let crt_bind_group =
            Self::make_texture_uniform_bg(&self.device, crt_bgl, &self.crt_params.0, &texture);
        self.crt_target.insert(CrtViewportTarget {
            extent,
            view,
            crt_bind_group,
        });
    }

    fn ensure_hdr_overlay_resources(
        &mut self,
        extent: (u32, u32),
        target_format: wgpu::TextureFormat,
    ) {
        if self.hdr_overlay_shader.is_none() {
            let shader = self
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("fn64 post-process hdr overlay shader"),
                    source: wgpu::ShaderSource::Wgsl(POST_HDR_OVERLAY_WGSL.into()),
                });
            let bgl = self
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("fn64 post-process hdr overlay bind group layout"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: wgpu::BufferSize::new(HDR_OVERLAY_PARAMS_BYTES),
                            },
                            count: None,
                        },
                    ],
                });
            let layout = self
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("fn64 post-process hdr overlay pipeline layout"),
                    bind_group_layouts: &[Some(&bgl)],
                    immediate_size: 0,
                });
            self.hdr_overlay_shader = Some(shader);
            self.hdr_overlay_bgl = Some(bgl);
            self.hdr_overlay_pipeline_layout = Some(layout);
        }
        self.ensure_output_pipelines(target_format, OutputPass::HdrOverlay);

        if self
            .hdr_overlay_targets
            .as_ref()
            .is_some_and(|targets| targets.extent == extent)
        {
            return;
        }
        let size = wgpu::Extent3d {
            width: extent.0.max(1),
            height: extent.1.max(1),
            depth_or_array_layers: 1,
        };
        let scene_texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64 post-process hdr scene target"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let overlay_texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64 post-process hdr overlay target"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: HDR_OVERLAY_TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let scene_view = scene_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let overlay_view = overlay_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bgl = self
            .hdr_overlay_bgl
            .as_ref()
            .expect("hdr_overlay_bgl ensured");
        let composite_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64 post-process hdr overlay bind group"),
            layout: bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&scene_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&overlay_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.hdr_overlay_params.0.as_entire_binding(),
                },
            ],
        });
        self.hdr_overlay_targets = Some(HdrOverlayTargets {
            extent,
            scene_view,
            overlay_view,
            composite_bg,
        });
    }

    fn ensure_output_pipelines(&mut self, format: wgpu::TextureFormat, pass: OutputPass) {
        let output = if self.output.format == format {
            &mut self.output
        } else {
            if !self.alt_output.select(|output| output.format == format) {
                self.alt_output.insert(OutputPipelines {
                    format,
                    present: Self::build_present_pipeline(
                        &self.device,
                        &self.present_pipeline_layout,
                        &self.present_shader,
                        format,
                    ),
                    remaster: None,
                    crt: None,
                    hdr_overlay: None,
                });
            }
            self.alt_output.current.as_mut().expect("alternate output")
        };
        match pass {
            OutputPass::Present => {}
            OutputPass::Remaster => {
                output.remaster.get_or_insert_with(|| Self::build_fullscreen_pipeline(
                    &self.device,
                    "fn64 post-process remaster lighting pipeline",
                    self.remaster_pipeline_layout.as_ref().expect("remaster layout"),
                    self.remaster_shader.as_ref().expect("remaster shader"),
                    format,
                ));
            }
            OutputPass::Crt => {
                output.crt.get_or_insert_with(|| {
                    Self::build_crt_pipeline(
                        &self.device,
                        self.crt_pipeline_layout.as_ref().expect("crt layout"),
                        self.crt_shader.as_ref().expect("crt shader"),
                        format,
                    )
                });
            }
            OutputPass::HdrOverlay => {
                output.hdr_overlay.get_or_insert_with(|| Self::build_fullscreen_pipeline(
                    &self.device,
                    "fn64 post-process hdr overlay pipeline",
                    self.hdr_overlay_pipeline_layout.as_ref().expect("hdr_overlay layout"),
                    self.hdr_overlay_shader.as_ref().expect("hdr_overlay shader"),
                    format,
                ));
            }
        }
    }

    fn output_for(&self, format: wgpu::TextureFormat) -> &OutputPipelines {
        if self.output.format == format {
            &self.output
        } else {
            self.alt_output
                .current
                .as_ref()
                .filter(|output| output.format == format)
                .expect("alternate output ensured")
        }
    }

    fn output_present_pipeline(&self, format: wgpu::TextureFormat) -> &wgpu::RenderPipeline {
        &self.output_for(format).present
    }

    fn output_remaster_pipeline(&self, format: wgpu::TextureFormat) -> &wgpu::RenderPipeline {
        self.output_for(format)
            .remaster
            .as_ref()
            .expect("output remaster ensured")
    }

    fn output_crt_pipeline(&self, format: wgpu::TextureFormat) -> &wgpu::RenderPipeline {
        self.output_for(format)
            .crt
            .as_ref()
            .expect("output crt ensured")
    }

    fn output_hdr_overlay_pipeline(&self, format: wgpu::TextureFormat) -> &wgpu::RenderPipeline {
        self.output_for(format)
            .hdr_overlay
            .as_ref()
            .expect("output hdr_overlay ensured")
    }

    fn crop_pipeline(&mut self, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
        if let Some((_, pipeline)) = self.crop_pipelines.iter().find(|(f, _)| *f == format) {
            return pipeline.clone();
        }
        let pipeline = Self::build_fullscreen_entry(
            &self.device,
            "fn64 solo screen present",
            &self.present_pipeline_layout,
            &self.present_shader,
            format,
            "fs_crop",
        );
        self.crop_pipelines.push((format, pipeline.clone()));
        pipeline
    }

    fn build_fullscreen_pipeline(
        device: &wgpu::Device,
        label: &str,
        layout: &wgpu::PipelineLayout,
        shader: &wgpu::ShaderModule,
        format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        Self::build_fullscreen_entry(device, label, layout, shader, format, "fs_main")
    }

    fn build_fullscreen_entry(
        device: &wgpu::Device,
        label: &str,
        layout: &wgpu::PipelineLayout,
        shader: &wgpu::ShaderModule,
        format: wgpu::TextureFormat,
        entry: &str,
    ) -> wgpu::RenderPipeline {
        device.recorded_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        })
    }

    fn build_present_pipeline(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        shader: &wgpu::ShaderModule,
        format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        Self::build_fullscreen_pipeline(
            device,
            "fn64 post-process present pipeline",
            layout,
            shader,
            format,
        )
    }

    fn build_crt_pipeline(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        shader: &wgpu::ShaderModule,
        format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        Self::build_fullscreen_pipeline(
            device,
            "fn64 post-process crt pipeline",
            layout,
            shader,
            format,
        )
    }

    fn make_single_texture_bg(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        texture: &wgpu::Texture,
    ) -> wgpu::BindGroup {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64 post-process field input bind group"),
            layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            }],
        })
    }

    fn make_texture_uniform_bg(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        params: &wgpu::Buffer,
        texture: &wgpu::Texture,
    ) -> wgpu::BindGroup {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64 post-process bind group"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: params.as_entire_binding(),
                },
            ],
        })
    }
}

#[derive(Clone, Copy)]
enum FieldPassKind {
    ViDeblur,
    Deband,
    Fxaa,
}

impl FieldPassKind {
    const fn wgsl(self) -> &'static str {
        match self {
            Self::ViDeblur => POST_VI_DEBLUR_WGSL,
            Self::Deband => POST_DEBAND_WGSL,
            Self::Fxaa => POST_FXAA_WGSL,
        }
    }

    const fn shader_label(self) -> &'static str {
        match self {
            Self::ViDeblur => "fn64 post-process vi-deblur shader",
            Self::Deband => "fn64 post-process deband shader",
            Self::Fxaa => "fn64 post-process fxaa shader",
        }
    }

    const fn pipeline_label(self) -> &'static str {
        match self {
            Self::ViDeblur => "fn64 post-process vi-deblur pipeline",
            Self::Deband => "fn64 post-process deband pipeline",
            Self::Fxaa => "fn64 post-process fxaa pipeline",
        }
    }

    const fn gpu_pass(self) -> GpuPass {
        match self {
            Self::ViDeblur => GpuPass::ViDeblur,
            Self::Deband => GpuPass::Deband,
            Self::Fxaa => GpuPass::Fxaa,
        }
    }

    const fn pass_label(self) -> &'static str {
        match self {
            Self::ViDeblur => "fn64 post-process vi-deblur pass",
            Self::Deband => "fn64 post-process deband pass",
            Self::Fxaa => "fn64 post-process fxaa pass",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shader_manifest::{
        POST_CRT_WGSL, POST_DEBAND_WGSL, POST_FXAA_WGSL, POST_HDR_OVERLAY_WGSL, POST_PRESENT_WGSL,
        POST_REMASTER_BLOOM_WGSL, POST_REMASTER_LIGHTING_WGSL, POST_VI_DEBLUR_WGSL,
        PRESENTATION_STATUS_REDUCE_1X_WGSL,
    };

    #[test]
    fn replay_cache_replaces_only_the_least_recently_used_entry() {
        let mut cache = TwoSlot::new();
        assert!(cache.is_empty());
        let mut allocations = 0;
        for width in [1280, 320, 1280, 320, 1920, 320, 1920] {
            if !cache.select(|&key| key == width) {
                allocations += 1;
                cache.insert(width);
            }
            assert_eq!(cache.current, Some(width));
        }
        assert_eq!(allocations, 3);
        assert!(!cache.select(|&key| key == 1280));
    }

    #[test]
    fn all_post_process_and_1x_status_wgsl_validate_with_naga() {
        let host_frag = crate::shader_manifest::host_replay_fragment_wgsl();
        for (name, source) in [
            ("post_vi_deblur", POST_VI_DEBLUR_WGSL),
            ("post_deband", POST_DEBAND_WGSL),
            ("post_fxaa", POST_FXAA_WGSL),
            ("post_present", POST_PRESENT_WGSL),
            ("post_remaster_bloom", POST_REMASTER_BLOOM_WGSL),
            ("post_remaster_lighting", POST_REMASTER_LIGHTING_WGSL),
            ("post_crt", POST_CRT_WGSL),
            ("post_hdr_overlay", POST_HDR_OVERLAY_WGSL),
            (
                "presentation_status_reduce_1x",
                PRESENTATION_STATUS_REDUCE_1X_WGSL,
            ),
            (
                "presentation_direct_compose",
                crate::shader_manifest::PRESENTATION_DIRECT_COMPOSE_WGSL,
            ),
            ("host_replay_fragment", host_frag.as_str()),
        ] {
            let module = naga::front::wgsl::parse_str(source)
                .unwrap_or_else(|error| panic!("{name} WGSL parses: {error}"));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            )
            .validate(&module)
            .unwrap_or_else(|error| panic!("{name} WGSL validates: {error:?}"));
        }
    }

    #[test]
    fn post_process_plan_composes_only_enabled_stages_in_canonical_order() {
        use PostPassKind::*;
        let bare = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Off,
            ..PostProcessConfig::default()
        };
        assert_eq!(bare.remaster_lighting, RemasterLightingMode::Off);
        assert_eq!(
            PostProcessPlan::build(bare, PostOutputEncoding::SdrSrgb).passes,
            vec![Present]
        );

        let default_plan =
            PostProcessPlan::build(PostProcessConfig::default(), PostOutputEncoding::SdrSrgb);
        assert_eq!(default_plan.passes, vec![Present]);

        let remaster_only = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Off,
            remaster_lighting: RemasterLightingMode::Subtle,
            ..PostProcessConfig::default()
        };
        assert_eq!(
            PostProcessPlan::build(remaster_only, PostOutputEncoding::SdrSrgb).passes,
            vec![Present, RemasterLighting]
        );

        let full = PostProcessConfig {
            crop: Default::default(),
            display_filter: PresentationDisplayFilter::Smooth,
            anti_aliasing: PresentationAntiAliasing::Fxaa,
            vi_deblur: true,
            deband: true,
            crt: PresentationCrtMode::ApertureGrille,
            integer_scale: true,
            hdr: PresentationHdrMode::Auto,
            remaster_lighting: RemasterLightingMode::Subtle,
        };
        let full_plan = PostProcessPlan::build(full, PostOutputEncoding::HdrScRgbLinear);
        assert_eq!(
            full_plan.passes,
            vec![ViDeblur, Deband, Fxaa, Present, RemasterLighting, Crt]
        );
        assert_eq!(
            full_plan.output_encoding,
            PostOutputEncoding::HdrScRgbLinear
        );
    }

    #[test]
    fn integer_scale_viewport_selects_exact_vertical_multiples_and_falls_back_cleanly() {
        // 320x240 on 1920x1080 at 4:3 -> 4x integer = 1280x960 centered.
        assert_eq!(
            presentation_viewport_for_config(
                (1920, 1080),
                (320, 240),
                PresentationFrameShape::Original,
                true,
            ),
            PresentationViewport {
                x: 320,
                y: 60,
                width: 1280,
                height: 960,
            }
        );
        // 639x237 (WM2000 active field) on 1920x1080 at 4:3 -> 4x vertical = 948px tall.
        let wm = presentation_viewport_for_config(
            (1920, 1080),
            (639, 237),
            PresentationFrameShape::Original,
            true,
        );
        assert_eq!(wm.height, 237 * 4);
        assert_eq!(wm.width, 1264);
        assert_eq!(wm.x, (1920 - 1264) / 2);
        assert_eq!(wm.y, (1080 - 948) / 2);

        // 16:9 widescreen on 1920x1080 with 240p source -> 4x = 1707x960.
        let wide = presentation_viewport_for_config(
            (1920, 1080),
            (320, 240),
            PresentationFrameShape::Widescreen,
            true,
        );
        assert_eq!(wide.height, 960);
        assert_eq!(wide.width, 1707);

        // Stretch mode scales each axis by its own integer multiple.
        assert_eq!(
            presentation_viewport_for_config(
                (1000, 800),
                (320, 240),
                PresentationFrameShape::Stretch,
                true,
            ),
            PresentationViewport {
                x: 20,
                y: 40,
                width: 960,
                height: 720,
            }
        );

        // Source larger than window (e.g. 4x 960p in 720p window) falls back to
        // standard aspect fit rather than clipping outside the surface.
        assert_eq!(
            presentation_viewport_for_config(
                (1280, 720),
                (1280, 960),
                PresentationFrameShape::Original,
                true,
            ),
            presentation_viewport((1280, 720), PresentationFrameShape::Original)
        );
    }

    #[test]
    fn surface_config_selects_srgb_for_sdr_and_hdr_capabilities_for_auto() {
        use wgpu::{
            SurfaceColorSpace, SurfaceColorSpaces, SurfaceFormatCapabilities, TextureFormat,
        };

        let metal_caps = [
            SurfaceFormatCapabilities {
                format: TextureFormat::Bgra8Unorm,
                color_spaces: SurfaceColorSpaces::SRGB,
            },
            SurfaceFormatCapabilities {
                format: TextureFormat::Bgra8UnormSrgb,
                color_spaces: SurfaceColorSpaces::SRGB,
            },
            SurfaceFormatCapabilities {
                format: TextureFormat::Rgba16Float,
                color_spaces: SurfaceColorSpaces::EXTENDED_SRGB_LINEAR,
            },
        ];
        let formats = [
            TextureFormat::Bgra8Unorm,
            TextureFormat::Bgra8UnormSrgb,
            TextureFormat::Rgba16Float,
        ];

        let sdr = select_surface_config(&formats, &metal_caps, PresentationHdrMode::Off).unwrap();
        assert_eq!(sdr.format, TextureFormat::Bgra8UnormSrgb);
        assert_eq!(sdr.color_space, SurfaceColorSpace::Srgb);
        assert_eq!(sdr.output_encoding, PostOutputEncoding::SdrSrgb);
        assert!(!sdr.hdr_active);

        let hdr = select_surface_config(&formats, &metal_caps, PresentationHdrMode::Auto).unwrap();
        assert_eq!(hdr.format, TextureFormat::Rgba16Float);
        assert_eq!(hdr.color_space, SurfaceColorSpace::ExtendedSrgbLinear);
        assert_eq!(hdr.output_encoding, PostOutputEncoding::HdrScRgbLinear);
        assert!(hdr.hdr_active);

        // HDR10 PQ fallback when scRGB is absent.
        let pq_caps = [
            SurfaceFormatCapabilities {
                format: TextureFormat::Bgra8UnormSrgb,
                color_spaces: SurfaceColorSpaces::SRGB,
            },
            SurfaceFormatCapabilities {
                format: TextureFormat::Rgb10a2Unorm,
                color_spaces: SurfaceColorSpaces::BT2100_PQ,
            },
        ];
        let pq = select_surface_config(
            &[TextureFormat::Bgra8UnormSrgb],
            &pq_caps,
            PresentationHdrMode::Auto,
        )
        .unwrap();
        assert_eq!(pq.format, TextureFormat::Rgb10a2Unorm);
        assert_eq!(pq.color_space, SurfaceColorSpace::Bt2100Pq);
        assert_eq!(pq.output_encoding, PostOutputEncoding::HdrBt2100Pq);
        assert!(pq.hdr_active);

        // SDR-only surface reports hdr_active = false even when Auto is requested.
        let sdr_only = [SurfaceFormatCapabilities {
            format: TextureFormat::Bgra8UnormSrgb,
            color_spaces: SurfaceColorSpaces::SRGB,
        }];
        let fallback = select_surface_config(
            &[TextureFormat::Bgra8UnormSrgb],
            &sdr_only,
            PresentationHdrMode::Auto,
        )
        .unwrap();
        assert_eq!(fallback.format, TextureFormat::Bgra8UnormSrgb);
        assert!(!fallback.hdr_active);
    }

    #[test]
    fn crop_viewport_preserves_split_aspect_and_fill() {
        use crate::SoloScreenCrop::*;
        use PresentationFrameShape::*;
        let fit = |mode, shape, integer| {
            let vp = presentation_viewport_for_crop(
                (1280, 960),
                (320, 240),
                shape,
                integer,
                crate::CropSettings { mode, inset_px: 0 },
            );
            (vp.width, vp.height)
        };
        assert_eq!(fit(QuadP2, Original, false), (1280, 960));
        assert_eq!(fit(Split2pBottom, Original, true), (1280, 480));
        assert_eq!(fit(Split2pRight, Original, false), (640, 960));
        assert_eq!(fit(Split2pRight, Stretch, false), (1280, 960));
    }

    #[test]
    fn effective_crt_scanlines_keeps_high_res_fields_in_crt_band() {
        assert_eq!(effective_crt_scanlines(240, 1080), 240);
        assert_eq!(effective_crt_scanlines(237, 948), 237);
        assert_eq!(effective_crt_scanlines(960, 1080), 240);
        assert_eq!(effective_crt_scanlines(480, 2160), 480);
    }

    #[test]
    fn studio_monitor_crt_plan_and_uniform_encoding() {
        use PostPassKind::*;
        let authentic_off = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Off,
            vi_deblur: false,
            crt: PresentationCrtMode::Off,
            ..PostProcessConfig::default()
        };
        assert_eq!(
            PostProcessPlan::build(authentic_off, PostOutputEncoding::SdrSrgb).passes,
            vec![Present]
        );

        let authentic_studio = PostProcessConfig {
            crt: PresentationCrtMode::StudioMonitor,
            ..authentic_off
        };
        assert_eq!(
            PostProcessPlan::build(authentic_studio, PostOutputEncoding::SdrSrgb).passes,
            vec![Present, Crt]
        );

        let mode_word = |mode: PresentationCrtMode| -> u32 {
            let bytes = CrtUniformKey::new(
                (1280, 960),
                240,
                mode,
                PostOutputEncoding::SdrSrgb,
                DEFAULT_HDR_PEAK_SCALE,
                DEFAULT_HDR_SDR_WHITE_NITS,
            )
            .to_bytes();
            u32::from_le_bytes(bytes[12..16].try_into().unwrap())
        };
        assert_eq!(mode_word(PresentationCrtMode::Off), 0);
        assert_eq!(mode_word(PresentationCrtMode::Scanlines), 1);
        assert_eq!(mode_word(PresentationCrtMode::ApertureGrille), 2);
        assert_eq!(mode_word(PresentationCrtMode::StudioMonitor), 3);
    }
}

#[cfg(all(test, feature = "host-gpu-tests"))]
mod gpu_tests {
    use super::*;
    use std::time::Duration;

    fn gpu_device() -> (wgpu::Device, wgpu::Queue, Duration) {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&Default::default()))
            .expect("host graphics adapter");
        eprintln!(
            "Presentation test adapter: {:?}",
            adapter.get_info().backend
        );
        let poll_timeout = crate::device::adapter_selection::poll_timeout_for_device_type(
            adapter.get_info().device_type,
        );
        let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))
            .expect("host graphics device");
        (device, queue, poll_timeout)
    }

    #[test]
    fn replay_reuses_live_targets_and_auxiliary_pipelines_until_disabled() {
        let (device, queue, timeout) = gpu_device();
        let texture = |width, height, format| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let field = texture(320, 240, wgpu::TextureFormat::Rgba8UnormSrgb);
        let live = texture(1280, 720, wgpu::TextureFormat::Rgba16Float);
        let replay = texture(320, 240, wgpu::TextureFormat::Rgba8UnormSrgb);
        let mut chain =
            PostProcessChain::new(&device, &queue, &field, wgpu::TextureFormat::Rgb10a2Unorm);
        let render = |chain: &mut PostProcessChain, target: &wgpu::Texture, config| {
            let mut encoder = device.create_command_encoder(&Default::default());
            chain.encode_for_format(
                &mut encoder,
                &target.create_view(&Default::default()),
                target.format(),
                PresentationViewport {
                    x: 0,
                    y: 0,
                    width: target.width(),
                    height: target.height(),
                },
                config,
                if target.format() == live.format() {
                    PostOutputEncoding::HdrScRgbLinear
                } else {
                    PostOutputEncoding::SdrSrgb
                },
            );
            queue.submit([encoder.finish()]);
        };
        let config = PostProcessConfig {
            crt: PresentationCrtMode::StudioMonitor,
            remaster_lighting: RemasterLightingMode::Subtle,
            ..PostProcessConfig::default()
        };
        // Count distinct GPU handles, keeping them alive so reuse of a freed ID cannot pass.
        let mut crt = std::collections::HashSet::new();
        let mut remaster = std::collections::HashSet::new();
        let mut pipelines = std::collections::HashSet::new();
        for _ in 0..4 {
            for target in [&live, &replay] {
                render(&mut chain, target, config);
                crt.insert(chain.crt_target.current.as_ref().unwrap().view.clone());
                let targets = chain.remaster_targets.current.as_ref().unwrap();
                remaster.insert((
                    targets.scene_view.clone(),
                    targets.bloom_a_view.clone(),
                    targets.bloom_b_view.clone(),
                ));
                pipelines.insert(chain.output_crt_pipeline(target.format()).clone());
            }
        }
        assert_eq!((crt.len(), remaster.len(), pipelines.len()), (2, 2, 2));
        render(
            &mut chain,
            &live,
            PostProcessConfig {
                crt: PresentationCrtMode::Off,
                ..config
            },
        );
        assert!(chain.crt_target.is_empty());
        assert!(!chain.remaster_targets.is_empty());
        render(&mut chain, &live, PostProcessConfig::default());
        assert!(chain.remaster_targets.is_empty());
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(timeout),
            })
            .unwrap();
    }

    fn render_chain_rgba8(
        source: (u32, u32, &[u8]),
        target: (u32, u32),
        config: PostProcessConfig,
    ) -> Vec<u8> {
        let (device, queue, timeout) = gpu_device();
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let (sw, sh, rgba) = source;
        let field = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: sw,
                height: sh,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            field.as_image_copy(),
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(sw * 4),
                rows_per_image: Some(sh),
            },
            field.size(),
        );
        let output = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: target.0,
                height: target.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut chain = PostProcessChain::new(&device, &queue, &field, format);
        let pitch = (target.0 * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(pitch) * u64::from(target.1),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        chain.encode(
            &mut encoder,
            &output.create_view(&Default::default()),
            PresentationViewport {
                x: 0,
                y: 0,
                width: target.0,
                height: target.1,
            },
            config,
            PostOutputEncoding::SdrSrgb,
        );
        encoder.copy_texture_to_buffer(
            output.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(target.1),
                },
            },
            output.size(),
        );
        let submission = queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let data = readback.slice(..).get_mapped_range().unwrap();
        data.chunks_exact(pitch as usize)
            .flat_map(|row| row[..target.0 as usize * 4].to_vec())
            .collect()
    }

    #[test]
    fn crop_preserves_off_and_isolates_every_quadrant() {
        use crate::SoloScreenCrop::*;
        let colors = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
        ];
        let pixels: Vec<u8> = (0..64)
            .flat_map(|i| colors[(i / 32) * 2 + (i % 8) / 4])
            .collect();
        let mut config = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Off,
            ..Default::default()
        };
        assert_eq!(render_chain_rgba8((8, 8, &pixels), (8, 8), config), pixels);
        config.display_filter = PresentationDisplayFilter::Smooth;
        config.anti_aliasing = PresentationAntiAliasing::Fxaa;
        config.vi_deblur = true;
        for (mode, color) in [QuadP1, QuadP2, QuadP3, QuadP4].into_iter().zip(colors) {
            config.crop.mode = mode;
            assert_eq!(
                render_chain_rgba8((8, 8, &pixels), (32, 24), config),
                color.repeat(32 * 24)
            );
        }
    }

    #[test]
    fn crop_isolates_deband_and_remaster_before_crt() {
        let mut config = PostProcessConfig {
            vi_deblur: true,
            deband: true,
            anti_aliasing: PresentationAntiAliasing::Fxaa,
            remaster_lighting: RemasterLightingMode::Subtle,
            ..Default::default()
        };
        config.crop.mode = crate::SoloScreenCrop::QuadP1;
        let reference = [80, 80, 80, 255].repeat(32 * 32);
        let mut split = reference.clone();
        for (i, pixel) in split.chunks_exact_mut(4).enumerate() {
            if i % 32 >= 16 || i / 32 >= 16 {
                pixel.copy_from_slice(&[88, 88, 88, 255]);
            }
        }
        for crt in [PresentationCrtMode::Off, PresentationCrtMode::StudioMonitor] {
            config.crt = crt;
            assert_eq!(
                render_chain_rgba8((32, 32, &split), (64, 48), config),
                render_chain_rgba8((32, 32, &reference), (64, 48), config),
                "neighboring seats must not bleed into the selected viewport"
            );
        }
    }

    #[test]
    fn vi_deblur_sharpens_blurred_ramp_without_ringing_flat_or_hard_steps() {
        let cfg = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Off,
            vi_deblur: true,
            ..PostProcessConfig::default()
        };
        // 3-tap VI-blurred horizontal step: [0, 0, 64, 192, 255, 255]
        let ramp: Vec<u8> = [0u8, 0, 64, 192, 255, 255]
            .into_iter()
            .flat_map(|v| [v, v, v, 255])
            .collect();
        let out = render_chain_rgba8((6, 1, &ramp), (6, 1), cfg);
        let vals: Vec<u8> = out.chunks_exact(4).map(|p| p[0]).collect();
        // Endpoints unchanged, blurred interior pixels pulled symmetrically crisper.
        assert_eq!(vals[0], 0);
        assert_eq!(vals[1], 0);
        assert!(
            vals[2] < 64,
            "expected deblurred lower ramp < 64, got {vals:?}"
        );
        assert!(
            vals[3] > 192,
            "expected deblurred upper ramp > 192, got {vals:?}"
        );
        assert_eq!(vals[4], 255);
        assert_eq!(vals[5], 255);

        // Hard step [0, 0, 255, 255] passes through byte-identical (no ringing).
        let hard: Vec<u8> = [0u8, 0, 255, 255]
            .into_iter()
            .flat_map(|v| [v, v, v, 255])
            .collect();
        assert_eq!(render_chain_rgba8((4, 1, &hard), (4, 1), cfg), hard);

        // Flat color passes through byte-identical.
        let flat: Vec<u8> = [32, 144, 178, 255].repeat(16);
        assert_eq!(render_chain_rgba8((4, 4, &flat), (4, 4), cfg), flat);
    }

    #[test]
    fn deband_pass_smooths_5551_sky_gradient_while_preserving_sharp_edges_and_flat_areas() {
        let w = 64usize;
        let h = 32usize;
        // Top half (y 0..16): 5-5-5-1 quantized sky gradient (8-pixel horizontal
        // bands stepping by 8 in G and B: 64, 72, 80, ..., 120).
        // Bottom-left (y 16..32, x 0..32): flat solid patch [180, 140, 60, 255].
        // Bottom-right (y 16..32, x 32..64): crisp high-contrast step (0 vs 255 at x=48).
        let mut src = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                if y < 16 {
                    let band = (x / 8) as u8;
                    let level = 64 + band * 8;
                    src[idx..idx + 4].copy_from_slice(&[32, level, level + 32, 255]);
                } else if x < 32 {
                    src[idx..idx + 4].copy_from_slice(&[180, 140, 60, 255]);
                } else if x < 48 {
                    src[idx..idx + 4].copy_from_slice(&[0, 0, 0, 255]);
                } else {
                    src[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }

        let off_cfg = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Off,
            deband: false,
            ..PostProcessConfig::default()
        };
        let on_cfg = PostProcessConfig {
            deband: true,
            ..off_cfg
        };

        let baseline = render_chain_rgba8((w as u32, h as u32, &src), (w as u32, h as u32), off_cfg);
        assert_eq!(baseline, src, "deband=false must be bit-identical to input");

        let debanded = render_chain_rgba8((w as u32, h as u32, &src), (w as u32, h as u32), on_cfg);

        // 1. Sky gradient (row y=8, x=4..60): baseline has only 8 quantized
        //    levels with 8-unit jumps; deband must introduce intermediate levels
        //    and reduce max adjacent jump.
        let sky_row = |buf: &[u8]| -> Vec<u8> {
            (4..60).map(|x| buf[(8 * w + x) * 4 + 1]).collect()
        };
        let base_sky = sky_row(&baseline);
        let deb_sky = sky_row(&debanded);
        let base_unique: std::collections::BTreeSet<u8> = base_sky.iter().copied().collect();
        let deb_unique: std::collections::BTreeSet<u8> = deb_sky.iter().copied().collect();
        let max_jump = |vals: &[u8]| -> u8 {
            vals.windows(2)
                .map(|pair| pair[0].abs_diff(pair[1]))
                .max()
                .unwrap_or(0)
        };
        assert_eq!(base_unique.len(), 8);
        assert_eq!(max_jump(&base_sky), 8);
        assert!(
            deb_unique.len() > base_unique.len() * 2,
            "deband must fill intermediate 8-bit gradient levels (base={}, debanded={})",
            base_unique.len(),
            deb_unique.len()
        );
        assert!(
            max_jump(&deb_sky) < 8,
            "deband must reduce 5-bit staircase jump (got max_jump={})",
            max_jump(&deb_sky)
        );

        // 2. Flat interior patch (y=24, x=8..24) must remain byte-identical.
        for x in 8..24 {
            let idx = (24 * w + x) * 4;
            assert_eq!(
                &debanded[idx..idx + 4],
                &[180, 140, 60, 255],
                "flat interior pixel ({x}, 24) must remain untouched"
            );
        }

        // 3. Sharp high-contrast edge at x=47/48 (y=24) must stay crisp.
        let left_edge = (24 * w + 47) * 4;
        let right_edge = (24 * w + 48) * 4;
        assert_eq!(&debanded[left_edge..left_edge + 4], &[0, 0, 0, 255]);
        assert_eq!(&debanded[right_edge..right_edge + 4], &[255, 255, 255, 255]);
    }

    #[test]
    fn crt_scanlines_and_aperture_grille_modulate_rows_and_triads() {
        let gray: Vec<u8> = [180, 180, 180, 255].repeat(8 * 4);
        let scan_cfg = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Off,
            crt: PresentationCrtMode::Scanlines,
            ..PostProcessConfig::default()
        };
        let scan = render_chain_rgba8((8, 4, &gray), (24, 16), scan_cfg);
        // Across the 4 rows of a single scanline (16/4 = 4 px/line), center row
        // must be brighter than inter-scanline gap row.
        let row_luma = |buf: &[u8], y: usize| -> u8 { buf[(y * 24 + 12) * 4] };
        let min_luma = (4..8).map(|y| row_luma(&scan, y)).min().unwrap();
        let max_luma = (4..8).map(|y| row_luma(&scan, y)).max().unwrap();
        assert!(
            max_luma > min_luma + 15,
            "CRT scanlines must modulate luminance across scanline height (min={min_luma}, max={max_luma})"
        );

        let grille_cfg = PostProcessConfig {
            crt: PresentationCrtMode::ApertureGrille,
            ..scan_cfg
        };
        let grille = render_chain_rgba8((8, 4, &gray), (24, 16), grille_cfg);
        let px = |x: usize| {
            let i = (6 * 24 + x) * 4;
            [grille[i], grille[i + 1], grille[i + 2]]
        };
        // Columns 9 (mod 3 == 0), 10 (mod 3 == 1), 11 (mod 3 == 2) emphasize R, G, B.
        let p0 = px(9);
        let p1 = px(10);
        let p2 = px(11);
        assert!(p0[0] > p0[1] && p0[0] > p0[2], "col%3==0 favors R: {p0:?}");
        assert!(p1[1] > p1[0] && p1[1] > p1[2], "col%3==1 favors G: {p1:?}");
        assert!(p2[2] > p2[0] && p2[2] > p2[1], "col%3==2 favors B: {p2:?}");
    }

    #[test]
    fn hdr_scrgb_and_full_composed_chain_execute_cleanly_on_rgba16float() {
        let (device, queue, timeout) = gpu_device();
        let src_format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let hdr_format = wgpu::TextureFormat::Rgba16Float;
        let field = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 8,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: src_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let white: Vec<u8> = [255, 255, 255, 255].repeat(8 * 4);
        queue.write_texture(
            field.as_image_copy(),
            &white,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8 * 4),
                rows_per_image: Some(4),
            },
            field.size(),
        );
        let output = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 16,
                height: 8,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: hdr_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut chain = PostProcessChain::new(&device, &queue, &field, hdr_format);
        let pitch = (16 * 8u32).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(pitch) * 8,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let full_cfg = PostProcessConfig {
            crop: Default::default(),
            display_filter: PresentationDisplayFilter::Smooth,
            anti_aliasing: PresentationAntiAliasing::Fxaa,
            vi_deblur: true,
            deband: true,
            crt: PresentationCrtMode::Scanlines,
            integer_scale: true,
            hdr: PresentationHdrMode::Auto,
            remaster_lighting: RemasterLightingMode::Off,
        };
        let mut encoder = device.create_command_encoder(&Default::default());
        chain.encode(
            &mut encoder,
            &output.create_view(&Default::default()),
            PresentationViewport {
                x: 0,
                y: 0,
                width: 16,
                height: 8,
            },
            full_cfg,
            PostOutputEncoding::HdrScRgbLinear,
        );
        encoder.copy_texture_to_buffer(
            output.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(8),
                },
            },
            output.size(),
        );
        let submission = queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let data = readback.slice(..).get_mapped_range().unwrap();
        // Verify f16 red channel at center pixel exceeds SDR 1.0 (0x3c00 in IEEE-754 binary16).
        let center_offset = 4 * pitch as usize + 8 * 8;
        let r_f16 = u16::from_le_bytes([data[center_offset], data[center_offset + 1]]);
        assert!(
            r_f16 > 0x3c00 && (r_f16 & 0x7c00) != 0x7c00,
            "expected finite HDR scRGB value > 1.0 (0x3c00), got f16 bits {r_f16:#06x}"
        );
    }

    #[test]
    fn hdr_overlay_compositing_keeps_ui_white_at_sdr_reference_on_scrgb_and_bt2100_pq() {
        let (device, queue, timeout) = gpu_device();
        let field = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let white: Vec<u8> = [255, 255, 255, 255].repeat(4 * 4);
        queue.write_texture(
            field.as_image_copy(),
            &white,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * 4),
                rows_per_image: Some(4),
            },
            field.size(),
        );
        let cfg = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Off,
            hdr: PresentationHdrMode::Auto,
            ..PostProcessConfig::default()
        };
        let vp = PresentationViewport {
            x: 0,
            y: 0,
            width: 16,
            height: 8,
        };
        let mut chain =
            PostProcessChain::new(&device, &queue, &field, wgpu::TextureFormat::Rgba16Float);

        // Build a minimal opaque-white fill pipeline targeting HDR_OVERLAY_TARGET_FORMAT
        // so we can draw an opaque white UI rectangle on x in 0..8 while leaving
        // x in 8..16 transparent (0, 0, 0, 0).
        let ui_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("test ui white shader"),
            source: wgpu::ShaderSource::Wgsl(
                "@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
                     var p = array<vec2<f32>, 3>(vec2(-1.0,-1.0), vec2(3.0,-1.0), vec2(-1.0,3.0));
                     return vec4<f32>(p[i], 0.0, 1.0);
                 }
                 @fragment fn fs() -> @location(0) vec4<f32> {
                     return vec4<f32>(1.0, 1.0, 1.0, 1.0);
                 }"
                .into(),
            ),
        });
        let ui_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("test ui white pipeline"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &ui_shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &ui_shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: HDR_OVERLAY_TARGET_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let draw_left_half_white =
            |encoder: &mut wgpu::CommandEncoder, overlay_view: &wgpu::TextureView| {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("test ui overlay pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: overlay_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&ui_pipeline);
                pass.set_scissor_rect(0, 0, 8, 8);
                pass.draw(0..3, 0..1);
            };

        // 1) scRGB linear (`Rgba16Float`): UI white stays 1.0 (0x3c00); game white lifts to 1.5 (0x3e00).
        let scrgb_out = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 16,
                height: 8,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let scrgb_pitch = (16 * 8u32).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let scrgb_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(scrgb_pitch) * 8,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        let overlay_view = chain.encode_hdr_scene(&mut encoder, (16, 8), vp, cfg);
        draw_left_half_white(&mut encoder, &overlay_view);
        chain.composite_hdr_overlay(
            &mut encoder,
            &scrgb_out.create_view(&Default::default()),
            PostOutputEncoding::HdrScRgbLinear,
        );
        encoder.copy_texture_to_buffer(
            scrgb_out.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &scrgb_buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(scrgb_pitch),
                    rows_per_image: Some(8),
                },
            },
            scrgb_out.size(),
        );
        let submission = queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        scrgb_buf
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        {
            let data = scrgb_buf.slice(..).get_mapped_range().unwrap();
            let ui_off = 4 * scrgb_pitch as usize + 2 * 8;
            let game_off = 4 * scrgb_pitch as usize + 12 * 8;
            let ui_r = u16::from_le_bytes([data[ui_off], data[ui_off + 1]]);
            let game_r = u16::from_le_bytes([data[game_off], data[game_off + 1]]);
            assert_eq!(
                ui_r, 0x3c00,
                "scRGB UI white must stay anchored at SDR 1.0 (0x3c00), got {ui_r:#06x}"
            );
            assert_eq!(
                game_r, 0x3e00,
                "scRGB HDR game white must lift to 1.5 (0x3e00), got {game_r:#06x}"
            );
        }

        // 2) BT.2100 PQ (`Rgb10a2Unorm`): UI white encodes 203 nits (~0.58 PQ = ~594/1023),
        // NOT 10,000 nits (1023/1023); HDR game white encodes ~304.5 nits (~635/1023).
        chain.set_surface_format(wgpu::TextureFormat::Rgb10a2Unorm);
        let pq_out = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 16,
                height: 8,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgb10a2Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let pq_pitch = (16 * 4u32).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let pq_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(pq_pitch) * 8,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        let overlay_view = chain.encode_hdr_scene(&mut encoder, (16, 8), vp, cfg);
        draw_left_half_white(&mut encoder, &overlay_view);
        chain.composite_hdr_overlay(
            &mut encoder,
            &pq_out.create_view(&Default::default()),
            PostOutputEncoding::HdrBt2100Pq,
        );
        encoder.copy_texture_to_buffer(
            pq_out.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &pq_buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pq_pitch),
                    rows_per_image: Some(8),
                },
            },
            pq_out.size(),
        );
        let submission = queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        pq_buf
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let data = pq_buf.slice(..).get_mapped_range().unwrap();
        let read_r10 = |x: usize| -> u32 {
            let off = 4 * pq_pitch as usize + x * 4;
            let word = u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
            word & 0x3ff
        };
        let ui_pq = read_r10(2);
        let game_pq = read_r10(12);
        assert!(
            (580..=610).contains(&ui_pq),
            "BT.2100 PQ UI white must map to ~203 nits (~594/1023), not 10,000 nits (1023); got {ui_pq}"
        );
        assert!(
            game_pq > ui_pq && game_pq < 700,
            "BT.2100 PQ HDR game white (304.5 nits) must exceed UI white ({ui_pq}) without clipping; got {game_pq}"
        );
    }

    #[test]
    fn studio_monitor_crt_live_toggle_keeps_off_bit_identical_to_baseline() {
        let (device, queue, timeout) = gpu_device();
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let (sw, sh) = (32u32, 24u32);
        let (tw, th) = (128u32, 96u32);
        let mut src = Vec::with_capacity((sw * sh * 4) as usize);
        for y in 0..sh {
            for x in 0..sw {
                let r = ((x * 8) & 0xff) as u8;
                let g = ((y * 10) & 0xff) as u8;
                let b = (((x + y) * 5) & 0xff) as u8;
                src.extend_from_slice(&[r, g, b, 255]);
            }
        }
        let field = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: sw,
                height: sh,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            field.as_image_copy(),
            &src,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(sw * 4),
                rows_per_image: Some(sh),
            },
            field.size(),
        );
        let output = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: tw,
                height: th,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let pitch = (tw * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(pitch) * u64::from(th),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut chain = PostProcessChain::new(&device, &queue, &field, format);
        let vp = PresentationViewport {
            x: 0,
            y: 0,
            width: tw,
            height: th,
        };
        let mut run_frame = |crt: PresentationCrtMode| -> Vec<u8> {
            let cfg = PostProcessConfig {
                anti_aliasing: PresentationAntiAliasing::Off,
                crt,
                ..PostProcessConfig::default()
            };
            let mut encoder = device.create_command_encoder(&Default::default());
            chain.encode(
                &mut encoder,
                &output.create_view(&Default::default()),
                vp,
                cfg,
                PostOutputEncoding::SdrSrgb,
            );
            encoder.copy_texture_to_buffer(
                output.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(pitch),
                        rows_per_image: Some(th),
                    },
                },
                output.size(),
            );
            let submission = queue.submit([encoder.finish()]);
            let (tx, rx) = std::sync::mpsc::channel();
            readback
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(timeout),
                })
                .unwrap();
            rx.recv_timeout(timeout).unwrap().unwrap();
            let pixels = {
                let data = readback.slice(..).get_mapped_range().unwrap();
                data.chunks_exact(pitch as usize)
                    .flat_map(|row| row[..tw as usize * 4].to_vec())
                    .collect()
            };
            readback.unmap();
            pixels
        };

        let baseline_off = run_frame(PresentationCrtMode::Off);
        let studio_on = run_frame(PresentationCrtMode::StudioMonitor);
        let toggled_back_off = run_frame(PresentationCrtMode::Off);

        assert_eq!(
            baseline_off, toggled_back_off,
            "Off mode must stay bit-identical to baseline before and after live Studio Monitor CRT toggle"
        );
        assert_ne!(
            studio_on, baseline_off,
            "Studio Monitor CRT must visibly modulate the presented frame"
        );
    }

    #[test]
    fn studio_monitor_crt_modulates_scanlines_grille_halation_and_brightness_across_4_3_and_16_9() {
        // 64x48 source field with four distinct quadrants:
        //   TL: mid-gray (180)
        //   TR: bright highlight (245)
        //   BL: pure black (0) with a bright white (255) patch in its center
        //   BR: darker midtone (96)
        let (sw, sh) = (64u32, 48u32);
        let mut field_rgba = vec![0u8; (sw * sh * 4) as usize];
        for y in 0..sh {
            for x in 0..sw {
                let v = if y < sh / 2 && x < sw / 2 {
                    180u8
                } else if y < sh / 2 {
                    245u8
                } else if x < sw / 2 {
                    if (12..20).contains(&x) && (32..40).contains(&y) {
                        255u8
                    } else {
                        0u8
                    }
                } else {
                    96u8
                };
                let i = ((y * sw + x) * 4) as usize;
                field_rgba[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }

        let cfg = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Off,
            crt: PresentationCrtMode::StudioMonitor,
            ..PostProcessConfig::default()
        };

        // Test both 4:3 (256x192, 4 px/scanline) and 16:9 (384x216, 4.5 px/scanline).
        for (label, target) in [("4:3", (256u32, 192u32)), ("16:9", (384u32, 216u32))] {
            let (tw, th) = (target.0 as usize, target.1 as usize);
            let out = render_chain_rgba8((sw, sh, &field_rgba), target, cfg);
            let px = |x: usize, y: usize| -> [u8; 3] {
                let i = (y * tw + x) * 4;
                [out[i], out[i + 1], out[i + 2]]
            };
            let row_luma = |x: usize, y: usize| -> f32 {
                let p = px(x, y);
                0.2126 * f32::from(p[0]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[2])
            };

            // 1. Mid-gray quadrant (TL) preserves balanced brightness (not dimmed by 50%).
            let tl_x0 = tw / 8;
            let tl_x1 = (tw * 3) / 8;
            let tl_y0 = th / 8;
            let tl_y1 = (th * 3) / 8;
            let mut sum = 0.0f64;
            let mut count = 0usize;
            for y in tl_y0..tl_y1 {
                for x in tl_x0..tl_x1 {
                    sum += f64::from(row_luma(x, y));
                    count += 1;
                }
            }
            let mean_tl = sum / count as f64;
            assert!(
                (165.0..=190.0).contains(&mean_tl),
                "{label}: Studio Monitor CRT midtone brightness must stay balanced near 180, got {mean_tl:.1}"
            );

            // 2. Gaussian scanlines modulate rows and beam blooms wider in highlights than darks.
            let sample_x_mid = (tl_x0 / 3) * 3;
            let mid_min = (tl_y0..tl_y0 + 12)
                .map(|y| row_luma(sample_x_mid, y))
                .fold(f32::INFINITY, f32::min);
            let mid_max = (tl_y0..tl_y0 + 12)
                .map(|y| row_luma(sample_x_mid, y))
                .fold(0.0f32, f32::max);
            assert!(
                mid_max > mid_min + 20.0,
                "{label}: expected clear Gaussian scanline modulation in midtones (min={mid_min:.1}, max={mid_max:.1})"
            );

            let sample_x_hi = (((tw * 3) / 4) / 3) * 3;
            let hi_min = (tl_y0..tl_y0 + 12)
                .map(|y| row_luma(sample_x_hi, y))
                .fold(f32::INFINITY, f32::min);
            let hi_max = (tl_y0..tl_y0 + 12)
                .map(|y| row_luma(sample_x_hi, y))
                .fold(0.0f32, f32::max);
            let sample_x_dark = (((tw * 3) / 4) / 3) * 3;
            let dark_y0 = (th * 5) / 8;
            let dark_min = (dark_y0..dark_y0 + 12)
                .map(|y| row_luma(sample_x_dark, y))
                .fold(f32::INFINITY, f32::min);
            let dark_max = (dark_y0..dark_y0 + 12)
                .map(|y| row_luma(sample_x_dark, y))
                .fold(0.0f32, f32::max);
            let hi_ratio = hi_min / hi_max.max(1.0);
            let dark_ratio = dark_min / dark_max.max(1.0);
            assert!(
                hi_ratio > dark_ratio,
                "{label}: brighter highlights must bloom wider (softer min/max ratio {hi_ratio:.3}) than darks ({dark_ratio:.3})"
            );

            // 3. RGB aperture-grille phosphor triads emphasize R, G, B cleanly on x % 3 == 0, 1, 2.
            let peak_y = (tl_y0..tl_y0 + 8)
                .max_by(|&a, &b| {
                    row_luma(sample_x_mid, a)
                        .partial_cmp(&row_luma(sample_x_mid, b))
                        .unwrap()
                })
                .unwrap();
            let p0 = px(sample_x_mid, peak_y);
            let p1 = px(sample_x_mid + 1, peak_y);
            let p2 = px(sample_x_mid + 2, peak_y);
            assert!(
                p0[0] > p0[1] && p0[0] > p0[2],
                "{label}: col%3==0 must favor R: {p0:?}"
            );
            assert!(
                p1[1] > p1[0] && p1[1] > p1[2],
                "{label}: col%3==1 must favor G: {p1:?}"
            );
            assert!(
                p2[2] > p2[0] && p2[2] > p2[1],
                "{label}: col%3==2 must favor B: {p2:?}"
            );

            // 4. Pure black stays exact 0 far from bright areas, while border of white patch
            //    shows subtle phosphor halation (non-zero glow without muddy blowout).
            assert_eq!(
                px(4, th - 4),
                [0, 0, 0],
                "{label}: pure black must stay exact 0 with zero black-level lift"
            );
            let patch_left_x = (12 * tw) / sw as usize;
            let patch_mid_y = (36 * th) / sh as usize;
            let halo = px(patch_left_x - 2, patch_mid_y);
            assert!(
                halo[0] > 0 && halo[0] < 90,
                "{label}: expected subtle phosphor halation next to bright white edge, got {halo:?}"
            );
        }

        // 5. HiDPI scaling (viewport.y >= 1600): integer 2-px phosphor stripes prevent moire.
        let hidpi_src: Vec<u8> = [180, 180, 180, 255].repeat(16 * 16);
        let hidpi = render_chain_rgba8((16, 16, &hidpi_src), (48, 1600), cfg);
        let hp = |x: usize, y: usize| -> [u8; 3] {
            let i = (y * 48 + x) * 4;
            [hidpi[i], hidpi[i + 1], hidpi[i + 2]]
        };
        let hy = 800usize;
        // 6-px triad: cols 18,19 favor R; 20,21 favor G; 22,23 favor B.
        for x in [18, 19] {
            let p = hp(x, hy);
            assert!(p[0] > p[1] && p[0] > p[2], "HiDPI col {x} favors R: {p:?}");
        }
        for x in [20, 21] {
            let p = hp(x, hy);
            assert!(p[1] > p[0] && p[1] > p[2], "HiDPI col {x} favors G: {p:?}");
        }
        for x in [22, 23] {
            let p = hp(x, hy);
            assert!(p[2] > p[0] && p[2] > p[1], "HiDPI col {x} favors B: {p:?}");
        }

        // 6. HDR Rgba16Float target produces finite non-NaN output on black, midtone, and white.
        let (device, queue, timeout) = gpu_device();
        let field = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: sw,
                height: sh,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            field.as_image_copy(),
            &field_rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(sw * 4),
                rows_per_image: Some(sh),
            },
            field.size(),
        );
        let (hw, hh) = (128u32, 96u32);
        let hdr_out = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: hw,
                height: hh,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut chain =
            PostProcessChain::new(&device, &queue, &field, wgpu::TextureFormat::Rgba16Float);
        let pitch = (hw * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(pitch) * u64::from(hh),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        chain.encode(
            &mut encoder,
            &hdr_out.create_view(&Default::default()),
            PresentationViewport {
                x: 0,
                y: 0,
                width: hw,
                height: hh,
            },
            PostProcessConfig {
                hdr: PresentationHdrMode::Auto,
                ..cfg
            },
            PostOutputEncoding::HdrScRgbLinear,
        );
        encoder.copy_texture_to_buffer(
            hdr_out.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(hh),
                },
            },
            hdr_out.size(),
        );
        let submission = queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let data = readback.slice(..).get_mapped_range().unwrap();
        let mut saw_positive = false;
        for y in 0..hh as usize {
            for x in 0..hw as usize {
                let base = y * pitch as usize + x * 8;
                for c in 0..3 {
                    let bits = u16::from_le_bytes([data[base + c * 2], data[base + c * 2 + 1]]);
                    let exp = (bits >> 10) & 0x1f;
                    let sign = bits >> 15;
                    assert_ne!(
                        exp, 0x1f,
                        "Studio Monitor CRT produced non-finite f16 ({bits:#06x}) at ({x}, {y}) ch {c}"
                    );
                    assert!(
                        sign == 0 || (bits & 0x7fff) == 0,
                        "Studio Monitor CRT produced negative f16 ({bits:#06x}) at ({x}, {y}) ch {c}"
                    );
                    if (bits & 0x7fff) != 0 {
                        saw_positive = true;
                    }
                }
            }
        }
        assert!(
            saw_positive,
            "HDR Studio Monitor CRT frame must not be degenerate all-black"
        );
    }

    fn f16_bits_to_f32(bits: u16) -> f32 {
        let sign = ((bits >> 15) & 1) as u32;
        let exp = ((bits >> 10) & 0x1f) as i32;
        let frac = (bits & 0x03ff) as u32;
        if exp == 0 {
            if frac == 0 {
                return f32::from_bits(sign << 31);
            }
            let val = (frac as f32) * 2.0f32.powi(-24);
            return if sign != 0 { -val } else { val };
        }
        if exp == 31 {
            return if frac == 0 {
                if sign != 0 {
                    f32::NEG_INFINITY
                } else {
                    f32::INFINITY
                }
            } else {
                f32::NAN
            };
        }
        let f_exp = ((exp - 15 + 127) as u32) << 23;
        let f_frac = frac << 13;
        f32::from_bits((sign << 31) | f_exp | f_frac)
    }

    #[test]
    fn remaster_lighting_subtle_blooms_highlights_grounds_crevices_and_keeps_blacks_clean() {
        // Test across both 4:3 (64x48) and 16:9 (64x36) targets.
        for (w, h) in [(64u32, 48u32), (64u32, 36u32)] {
            let mut img = [0u8, 0, 0, 255].repeat((w * h) as usize);
            let set_px = |buf: &mut [u8], x: u32, y: u32, r: u8, g: u8, b: u8| {
                let i = ((y * w + x) * 4) as usize;
                buf[i] = r;
                buf[i + 1] = g;
                buf[i + 2] = b;
                buf[i + 3] = 255;
            };
            // Top-left quadrant (0..24, 0..16): pure black (0, 0, 0).
            // Top-right quadrant (32..64, 0..16): uniform dark region (36, 36, 36).
            for y in 0..16 {
                for x in 32..w {
                    set_px(&mut img, x, y, 36, 36, 36);
                }
            }
            // Bottom-left (0..32, 16..h): bright 8x8 white highlight centered at (16, 26) on black.
            for y in 22..30 {
                for x in 12..20 {
                    set_px(&mut img, x, y, 255, 255, 255);
                }
            }
            // Bottom-right (32..64, 16..h): midtone lit floor (140, 140, 140) with a
            // 3x3 concave crevice pocket (80, 80, 80) centered at (48, 26).
            for y in 16..h {
                for x in 32..w {
                    set_px(&mut img, x, y, 140, 140, 140);
                }
            }
            for y in 25..28 {
                for x in 47..50 {
                    set_px(&mut img, x, y, 80, 80, 80);
                }
            }

            let off_cfg = PostProcessConfig {
                anti_aliasing: PresentationAntiAliasing::Off,
                remaster_lighting: RemasterLightingMode::Off,
                ..PostProcessConfig::default()
            };
            let subtle_cfg = PostProcessConfig {
                remaster_lighting: RemasterLightingMode::Subtle,
                ..off_cfg
            };

            let off_out = render_chain_rgba8((w, h, &img), (w, h), off_cfg);
            assert_eq!(
                off_out, img,
                "RemasterLightingMode::Off must be bit-identical to baseline ({w}x{h})"
            );

            let subtle_out = render_chain_rgba8((w, h, &img), (w, h), subtle_cfg);
            let px = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
                let i = ((y * w + x) * 4) as usize;
                [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
            };

            // 1) Pure black far from highlight stays exact 0 (zero washout).
            assert_eq!(
                px(&subtle_out, 4, 4),
                [0, 0, 0, 255],
                "pure black must remain 0 in Subtle mode ({w}x{h})"
            );

            // 2) Uniform dark region far from highlight is NOT washed out or muddied.
            assert_eq!(
                px(&subtle_out, 56, 4),
                [36, 36, 36, 255],
                "uniform dark region must remain unchanged ({w}x{h})"
            );

            // 3) Bright highlight (> 0.82) measurably blooms into neighboring black pixels.
            let adjacent_bloom = px(&subtle_out, 21, 26);
            assert!(
                adjacent_bloom[0] > 10 && adjacent_bloom[0] < 120,
                "expected subtle measurable bloom halo next to highlight, got {adjacent_bloom:?} ({w}x{h})"
            );
            // Bloom falls off smoothly with distance.
            let farther_bloom = px(&subtle_out, 24, 26);
            assert!(
                farther_bloom[0] < adjacent_bloom[0],
                "bloom halo must fall off smoothly: adj={adjacent_bloom:?}, far={farther_bloom:?} ({w}x{h})"
            );

            // 4) Midtone concave crevice gets subtle grounded contact darkening (never crushed).
            let crevice_off = px(&off_out, 48, 26)[0];
            let crevice_subtle = px(&subtle_out, 48, 26)[0];
            assert!(
                crevice_subtle < crevice_off && crevice_subtle >= crevice_off - 16,
                "expected subtle contact shadow darkening in midtone crevice: off={crevice_off}, subtle={crevice_subtle} ({w}x{h})"
            );

            // 5) Flat midtone away from crevice & highlight stays untouched.
            assert_eq!(
                px(&subtle_out, 60, 26),
                [140, 140, 140, 255],
                "flat midtone must remain untouched ({w}x{h})"
            );

            // 6) Crisp 2D high-contrast HUD edge (bright glyph 210 on dark backdrop 50,
            // sqrt-luma delta > 0.56 and below bloom threshold) suppresses contact
            // darkening completely; mid-contrast HUD (160 glyph on 60 backdrop) stays
            // strictly bounded within the 0.82 linear floor while flat backdrop stays exact.
            let mut hud_img = [0u8, 0, 0, 255].repeat((w * h) as usize);
            for y in 0..h {
                for x in 0..w {
                    let v = if (28..36).contains(&x) && (16..20).contains(&y) {
                        210u8
                    } else {
                        50u8
                    };
                    set_px(&mut hud_img, x, y, v, v, v);
                }
            }
            let hud_subtle = render_chain_rgba8((w, h, &hud_img), (w, h), subtle_cfg);
            assert_eq!(
                px(&hud_subtle, 27, 18),
                [50, 50, 50, 255],
                "high-contrast 2D HUD edge (delta > 0.56) must suppress contact darkening ({w}x{h})"
            );

            let mut mid_hud_img = [0u8, 0, 0, 255].repeat((w * h) as usize);
            for y in 0..h {
                for x in 0..w {
                    let v = if (28..36).contains(&x) && (16..20).contains(&y) {
                        160u8
                    } else {
                        60u8
                    };
                    set_px(&mut mid_hud_img, x, y, v, v, v);
                }
            }
            let mid_hud_subtle = render_chain_rgba8((w, h, &mid_hud_img), (w, h), subtle_cfg);
            let mid_edge = px(&mid_hud_subtle, 27, 18)[0];
            assert!(
                (54..=60).contains(&mid_edge),
                "mid-contrast HUD edge (160 on 60) must stay bounded above the 0.82 linear floor, got {mid_edge} ({w}x{h})"
            );
            assert_eq!(
                px(&mid_hud_subtle, 4, 4),
                [60, 60, 60, 255],
                "flat mid-contrast HUD backdrop away from glyph must stay unchanged ({w}x{h})"
            );
        }
    }

    #[test]
    fn remaster_lighting_live_toggle_and_hdr_rgba16float_stay_finite_and_bit_identical_when_off() {
        let (device, queue, timeout) = gpu_device();
        let (w, h) = (32u32, 18u32);
        let mut src_rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let v = if (12..20).contains(&x) && (6..12).contains(&y) {
                    255u8
                } else if x >= 24 {
                    30u8
                } else {
                    0u8
                };
                src_rgba[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let field = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            field.as_image_copy(),
            &src_rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            field.size(),
        );
        let sdr_target = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: field.size(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let hdr_target = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: field.size(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut chain =
            PostProcessChain::new(&device, &queue, &field, wgpu::TextureFormat::Rgba8UnormSrgb);
        let vp = PresentationViewport {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };
        let sdr_pitch = (w * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let sdr_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(sdr_pitch) * u64::from(h),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let run_sdr = |chain: &mut PostProcessChain, mode: RemasterLightingMode, crt: PresentationCrtMode| -> Vec<u8> {
            let cfg = PostProcessConfig {
                anti_aliasing: PresentationAntiAliasing::Off,
                crt,
                remaster_lighting: mode,
                ..PostProcessConfig::default()
            };
            let mut encoder = device.create_command_encoder(&Default::default());
            chain.encode(
                &mut encoder,
                &sdr_target.create_view(&Default::default()),
                vp,
                cfg,
                PostOutputEncoding::SdrSrgb,
            );
            encoder.copy_texture_to_buffer(
                sdr_target.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &sdr_buf,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(sdr_pitch),
                        rows_per_image: Some(h),
                    },
                },
                sdr_target.size(),
            );
            let sub = queue.submit([encoder.finish()]);
            let (tx, rx) = std::sync::mpsc::channel();
            sdr_buf
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(sub),
                    timeout: Some(timeout),
                })
                .unwrap();
            rx.recv_timeout(timeout).unwrap().unwrap();
            let out = {
                let data = sdr_buf.slice(..).get_mapped_range().unwrap();
                data.chunks_exact(sdr_pitch as usize)
                    .flat_map(|row| row[..w as usize * 4].to_vec())
                    .collect()
            };
            sdr_buf.unmap();
            out
        };

        // Live toggle Off -> Subtle -> Off -> Subtle -> Off on the same chain.
        let off_1 = run_sdr(&mut chain, RemasterLightingMode::Off, PresentationCrtMode::Off);
        assert!(
            chain.remaster_targets.is_empty(),
            "Off mode must not allocate remaster intermediate targets"
        );
        let subtle_1 = run_sdr(&mut chain, RemasterLightingMode::Subtle, PresentationCrtMode::Off);
        assert!(
            !chain.remaster_targets.is_empty(),
            "Subtle mode allocates remaster intermediate targets"
        );
        let off_2 = run_sdr(&mut chain, RemasterLightingMode::Off, PresentationCrtMode::Off);
        assert!(
            chain.remaster_targets.is_empty(),
            "toggling Subtle -> Off must immediately release remaster intermediate targets"
        );
        let subtle_2 = run_sdr(&mut chain, RemasterLightingMode::Subtle, PresentationCrtMode::Off);
        assert!(!chain.remaster_targets.is_empty());
        let off_3 = run_sdr(&mut chain, RemasterLightingMode::Off, PresentationCrtMode::Off);
        assert!(
            chain.remaster_targets.is_empty(),
            "subsequent Subtle -> Off toggle must release remaster intermediate targets"
        );
        assert_eq!(off_1, src_rgba);
        assert_eq!(off_1, off_2);
        assert_eq!(off_1, off_3);
        assert_eq!(subtle_1, subtle_2);
        assert_ne!(subtle_1, off_1);

        // Composing Subtle + CRT (both Scanlines and StudioMonitor) runs cleanly
        // in linear space without double gamma, and toggling back to Off frees
        // remaster_targets.
        let subtle_crt = run_sdr(
            &mut chain,
            RemasterLightingMode::Subtle,
            PresentationCrtMode::Scanlines,
        );
        assert_ne!(subtle_crt, subtle_1);
        let subtle_studio = run_sdr(
            &mut chain,
            RemasterLightingMode::Subtle,
            PresentationCrtMode::StudioMonitor,
        );
        assert!(!chain.remaster_targets.is_empty());
        let studio_only = run_sdr(
            &mut chain,
            RemasterLightingMode::Off,
            PresentationCrtMode::StudioMonitor,
        );
        assert!(
            chain.remaster_targets.is_empty(),
            "disabling RemasterLighting while StudioMonitor CRT remains on must free remaster_targets"
        );
        assert_ne!(subtle_studio, studio_only);
        assert_eq!(
            &subtle_studio[0..4],
            &[0, 0, 0, 255],
            "Subtle + StudioMonitor CRT must preserve exact black at corner"
        );

        // HDR Rgba16Float path: zero NaN/Inf across all pixels, black stays 0.0,
        // highlight exceeds SDR 1.0 cleanly.
        let hdr_pitch = (w * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let hdr_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(hdr_pitch) * u64::from(h),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let hdr_cfg = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Off,
            hdr: PresentationHdrMode::Auto,
            remaster_lighting: RemasterLightingMode::Subtle,
            ..PostProcessConfig::default()
        };
        let mut encoder = device.create_command_encoder(&Default::default());
        chain.encode_for_format(
            &mut encoder,
            &hdr_target.create_view(&Default::default()),
            wgpu::TextureFormat::Rgba16Float,
            vp,
            hdr_cfg,
            PostOutputEncoding::HdrScRgbLinear,
        );
        encoder.copy_texture_to_buffer(
            hdr_target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &hdr_buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(hdr_pitch),
                    rows_per_image: Some(h),
                },
            },
            hdr_target.size(),
        );
        let sub = queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        hdr_buf
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(sub),
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let data = hdr_buf.slice(..).get_mapped_range().unwrap();
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * hdr_pitch as usize + x * 8;
                for ch in 0..4 {
                    let bits = u16::from_le_bytes([data[off + ch * 2], data[off + ch * 2 + 1]]);
                    let val = f16_bits_to_f32(bits);
                    assert!(
                        val.is_finite() && val >= 0.0,
                        "non-finite or negative f16 at ({x},{y}) ch {ch}: {val} ({bits:#06x})"
                    );
                }
            }
        }
        // Corner black (0, 0) stays exact 0.0; highlight center (16, 9) lifts > 1.0.
        let black_r = f16_bits_to_f32(u16::from_le_bytes([data[0], data[1]]));
        assert_eq!(black_r, 0.0, "HDR black must stay 0.0");
        let hi_off = 9 * hdr_pitch as usize + 16 * 8;
        let hi_r = f16_bits_to_f32(u16::from_le_bytes([data[hi_off], data[hi_off + 1]]));
        assert!(
            hi_r > 1.0 && hi_r.is_finite(),
            "HDR highlight must lift > 1.0 finitely, got {hi_r}"
        );
    }

    #[test]
    fn prewarm_pipelines_eliminates_lazy_pipeline_creation_on_first_encode() {
        let (device, queue, _timeout) = gpu_device();
        let (w, h) = (32u32, 24u32);
        let field = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("prewarm-test-field"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let sdr_format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("prewarm-test-target"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: sdr_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let vp = PresentationViewport {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };

        // 1. Default preset (Present only, no FXAA).
        let default_cfg = PostProcessConfig::default();
        let mut chain = PostProcessChain::new(&device, &queue, &field, sdr_format);
        chain.prewarm_pipelines(default_cfg, PostOutputEncoding::SdrSrgb, (w, h));
        assert!(chain.fxaa[0].is_none());
        let before = crate::pipeline_timing::pipeline_totals().0;
        let mut encoder = device.create_command_encoder(&Default::default());
        chain.encode(&mut encoder, &target_view, vp, default_cfg, PostOutputEncoding::SdrSrgb);
        queue.submit([encoder.finish()]);
        assert_eq!(crate::pipeline_timing::pipeline_totals().0, before);

        // 2. FXAA + Deband + Remaster Lighting preset.
        let remaster_cfg = PostProcessConfig {
            anti_aliasing: PresentationAntiAliasing::Fxaa,
            deband: true,
            remaster_lighting: RemasterLightingMode::Subtle,
            ..PostProcessConfig::default()
        };
        let mut remaster_chain = PostProcessChain::new(&device, &queue, &field, sdr_format);
        remaster_chain.prewarm_pipelines(remaster_cfg, PostOutputEncoding::SdrSrgb, (w, h));
        assert!(remaster_chain.fxaa[0].is_some());
        assert!(remaster_chain.deband[0].is_some());
        assert!(remaster_chain.remaster_bloom.is_some());
        assert!(remaster_chain.output.remaster.is_some());
        let before = crate::pipeline_timing::pipeline_totals().0;
        let mut encoder = device.create_command_encoder(&Default::default());
        remaster_chain.encode(
            &mut encoder,
            &target_view,
            vp,
            remaster_cfg,
            PostOutputEncoding::SdrSrgb,
        );
        queue.submit([encoder.finish()]);
        assert_eq!(crate::pipeline_timing::pipeline_totals().0, before);

        // 3. Studio Monitor CRT preset.
        let crt_cfg = PostProcessConfig {
            crt: PresentationCrtMode::StudioMonitor,
            ..PostProcessConfig::default()
        };
        let mut crt_chain = PostProcessChain::new(&device, &queue, &field, sdr_format);
        crt_chain.prewarm_pipelines(crt_cfg, PostOutputEncoding::SdrSrgb, (w, h));
        assert!(crt_chain.output.crt.is_some());
        let before = crate::pipeline_timing::pipeline_totals().0;
        let mut encoder = device.create_command_encoder(&Default::default());
        crt_chain.encode(&mut encoder, &target_view, vp, crt_cfg, PostOutputEncoding::SdrSrgb);
        queue.submit([encoder.finish()]);
        assert_eq!(crate::pipeline_timing::pipeline_totals().0, before);

        // 4. HDR overlay transition (first menu open) is also prewarmed.
        let hdr_format = wgpu::TextureFormat::Rgba16Float;
        let hdr_target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("prewarm-test-hdr-target"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: hdr_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let hdr_view = hdr_target.create_view(&wgpu::TextureViewDescriptor::default());
        let hdr_cfg = PostProcessConfig {
            hdr: PresentationHdrMode::Auto,
            remaster_lighting: RemasterLightingMode::Subtle,
            ..PostProcessConfig::default()
        };
        let mut hdr_chain = PostProcessChain::new(&device, &queue, &field, hdr_format);
        hdr_chain.prewarm_pipelines(hdr_cfg, PostOutputEncoding::HdrScRgbLinear, (w, h));
        assert!(hdr_chain.output.hdr_overlay.is_some());
        assert!(hdr_chain.output.remaster.is_some());
        let before = crate::pipeline_timing::pipeline_totals().0;
        let mut encoder = device.create_command_encoder(&Default::default());
        let _overlay = hdr_chain.encode_hdr_scene(&mut encoder, (w, h), vp, hdr_cfg);
        hdr_chain.composite_hdr_overlay(&mut encoder, &hdr_view, PostOutputEncoding::HdrScRgbLinear);
        queue.submit([encoder.finish()]);
        assert_eq!(
            crate::pipeline_timing::pipeline_totals().0,
            before,
            "first HDR overlay transition after prewarm_pipelines must create zero pipelines"
        );
    }
}

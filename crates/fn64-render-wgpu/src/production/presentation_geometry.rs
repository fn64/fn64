//! Publication and scanout identity for the optional host-resolution image.

mod detail;
mod gpu_compose;
pub(crate) mod host_draw;
pub(crate) mod motion;
pub(crate) mod replay;
pub(super) mod trace;
mod worker;

#[cfg(all(test, feature = "host-gpu-tests"))]
pub(crate) fn detail_tables_for_test(
    native: &fn64_render::PresentedPostViField,
    key: ColorTargetKey,
    scale: u32,
) -> detail::ComposeTables {
    detail::tables(native, key, scale, PresentationComposeMode::Direct)
        .expect("valid test scanout tables")
}

pub use gpu_compose::{GpuComposedImage, GpuDeviceToken};
#[cfg(all(test, feature = "host-gpu-tests"))]
pub(crate) use gpu_compose::GpuComposer;
pub use motion::{MotionRenderRefusal, MotionSlotKey, VramBudgetSnapshot};
pub use trace::SelectRow as GeometryTraceSelect;
pub use worker::{MotionEndpointKey, MotionEndpoints};

/// Public submission descriptor for one optional 120 Hz motion scratch slot on
/// the presentation geometry worker.
pub struct MotionSlotRequest {
    pub slot_key: MotionSlotKey,
    pub pair: Arc<crate::interpolation::PlannedPair>,
    pub prev_sample: Arc<crate::hle::provenance::HleViewSample>,
    pub curr_sample: Arc<crate::hle::provenance::HleViewSample>,
    pub endpoints: MotionEndpoints,
    pub native: fn64_render::PresentedPostViField,
    pub alpha: crate::interpolation::RationalAlpha,
    pub scale: PresentationGeometryScale,
    pub msaa: PresentationMsaa,
    pub force_full_reconstruct: bool,
}

use super::WgpuBackend;
use crate::targets::ResidentColorTarget;
use crate::{ColorTargetKey, RetrievedTriangleDraw, TmemGpuProjection, TriangleTargetExtent};
use fn64_render::PresentationGeometryUnavailable as Refusal;
use fn64_render_ir::{CompletedWrite, ResourceRegion, SubmissionIdentity};
pub(super) use replay::MemberPlan;
use replay::{DrawTiles, Histories, Op};
use std::{borrow::Cow, collections::HashMap};

use std::sync::{atomic::Ordering, Arc};

/// Granular diagnostic naming why upscaled presentation fell back to 1x native.
///
/// Maps 1:1 onto a [`fn64_render::PresentationGeometryUnavailable`] refusal
/// while preserving the exact sub-cause for side-panel and trace reporting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationFallbackDiagnostic {
    NotRequested,
    AwaitingPublishedTarget,
    HistoryEmpty,
    HistoryUnsupportedDraw,
    HistoryPackedFill,
    HistoryNoGuestBytes,
    HistoryUnknownDepth,
    HistoryTooManyDraws,
    HistoryPacketUnprepared,
    ScanoutMissingRegisters,
    ScanoutBlanked,
    ScanoutUnsupportedScaleOrMode,
    ScanoutPixelFormatMismatch,
    ScanoutWidthMismatch,
    ScanoutOriginOutOfBounds,
    ScanoutNativeMeanFiltered,
    ScanoutAxisOutOfBounds,
    ScanoutExtentTooLarge,
    GuestFramebufferOverwritten {
        dirty_pixels: u32,
        sampled_pixels: u32,
    },
    SettingChanged,
    GpuRenderFailed,
    WorkerSuperseded,
    WorkerTimedOut,
    WorkerUnavailable,
}

impl PresentationFallbackDiagnostic {
    pub const fn refusal(self) -> Refusal {
        match self {
            Self::NotRequested => Refusal::NotRequested,
            Self::AwaitingPublishedTarget | Self::HistoryEmpty => Refusal::AwaitingPublishedTarget,
            Self::HistoryUnsupportedDraw
            | Self::HistoryPackedFill
            | Self::HistoryNoGuestBytes
            | Self::HistoryUnknownDepth
            | Self::HistoryTooManyDraws
            | Self::HistoryPacketUnprepared => Refusal::UnsupportedTask,
            Self::ScanoutMissingRegisters
            | Self::ScanoutBlanked
            | Self::ScanoutUnsupportedScaleOrMode
            | Self::ScanoutPixelFormatMismatch
            | Self::ScanoutWidthMismatch
            | Self::ScanoutOriginOutOfBounds
            | Self::ScanoutNativeMeanFiltered
            | Self::ScanoutAxisOutOfBounds
            | Self::ScanoutExtentTooLarge => Refusal::UnsupportedScanout,
            Self::GuestFramebufferOverwritten { .. } => Refusal::GuestFramebufferChanged,
            Self::SettingChanged => Refusal::SettingChanged,
            Self::GpuRenderFailed => Refusal::GpuRenderFailed,
            Self::WorkerSuperseded => Refusal::Superseded,
            Self::WorkerTimedOut => Refusal::TimedOut,
            Self::WorkerUnavailable => Refusal::WorkerUnavailable,
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::NotRequested => "not-requested",
            Self::AwaitingPublishedTarget => "awaiting-target",
            Self::HistoryEmpty => "history-empty",
            Self::HistoryUnsupportedDraw => "history-unsupported-draw",
            Self::HistoryPackedFill => "history-packed-fill",
            Self::HistoryNoGuestBytes => "history-no-guest-bytes",
            Self::HistoryUnknownDepth => "history-unknown-depth",
            Self::HistoryTooManyDraws => "history-too-many-draws",
            Self::HistoryPacketUnprepared => "history-packet-unprepared",
            Self::ScanoutMissingRegisters => "scanout-missing-registers",
            Self::ScanoutBlanked => "scanout-blanked",
            Self::ScanoutUnsupportedScaleOrMode => "scanout-unsupported-scale-or-mode",
            Self::ScanoutPixelFormatMismatch => "scanout-pixel-format-mismatch",
            Self::ScanoutWidthMismatch => "scanout-width-mismatch",
            Self::ScanoutOriginOutOfBounds => "scanout-origin-out-of-bounds",
            Self::ScanoutNativeMeanFiltered => "scanout-native-mean-filtered",
            Self::ScanoutAxisOutOfBounds => "scanout-axis-out-of-bounds",
            Self::ScanoutExtentTooLarge => "scanout-extent-too-large",
            Self::GuestFramebufferOverwritten { .. } => "guest-fb-overwritten",
            Self::SettingChanged => "setting-changed",
            Self::GpuRenderFailed => "gpu-render-failed",
            Self::WorkerSuperseded => "worker-superseded",
            Self::WorkerTimedOut => "worker-timed-out",
            Self::WorkerUnavailable => "worker-unavailable",
        }
    }

    fn from_scanout(rejection: detail::ScanoutRejection) -> Self {
        match rejection {
            detail::ScanoutRejection::MissingRegisters => Self::ScanoutMissingRegisters,
            detail::ScanoutRejection::Blanked => Self::ScanoutBlanked,
            detail::ScanoutRejection::UnsupportedScaleOrMode => Self::ScanoutUnsupportedScaleOrMode,
            detail::ScanoutRejection::PixelFormatMismatch => Self::ScanoutPixelFormatMismatch,
            detail::ScanoutRejection::WidthMismatch => Self::ScanoutWidthMismatch,
            detail::ScanoutRejection::OriginOutOfBounds => Self::ScanoutOriginOutOfBounds,
            detail::ScanoutRejection::NativeMeanFiltered => Self::ScanoutNativeMeanFiltered,
            detail::ScanoutRejection::AxisOutOfBounds => Self::ScanoutAxisOutOfBounds,
        }
    }

    fn from_loss(loss: Option<replay::Loss>) -> Self {
        match loss {
            None => Self::HistoryPacketUnprepared,
            Some(replay::Loss::UnsupportedDraw) => Self::HistoryUnsupportedDraw,
            Some(replay::Loss::PackedFill) => Self::HistoryPackedFill,
            Some(replay::Loss::NoGuestBytes) => Self::HistoryNoGuestBytes,
            Some(replay::Loss::UnknownDepth) => Self::HistoryUnknownDepth,
            Some(replay::Loss::TooManyDraws) => Self::HistoryTooManyDraws,
            Some(replay::Loss::AlreadyLost) => Self::HistoryUnsupportedDraw,
        }
    }
}

impl std::fmt::Display for PresentationFallbackDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GuestFramebufferOverwritten {
                dirty_pixels,
                sampled_pixels,
            } => write!(
                f,
                "guest-fb-overwritten ({dirty_pixels}/{sampled_pixels} sampled pixels modified)"
            ),
            other => f.write_str(other.code()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PresentationGeometryScale {
    X2 = 1,
    X4 = 2,
    X8 = 3,
}

impl PresentationGeometryScale {
    pub const fn factor(self) -> u32 {
        match self {
            Self::X2 => 2,
            Self::X4 => 4,
            Self::X8 => 8,
        }
    }
}

/// How the host-resolution raster becomes the delivered image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PresentationComposeMode {
    /// Resample the multisampled raster along the exact VI scanout mapping.
    #[default]
    Direct = 0,
    /// Keep each native VI pixel's mean and its 3x3 material palette
    /// (`presentation_detail_compose.wgsl`). Supports 2x and 4x only.
    NativeMean = 1,
}

impl PresentationComposeMode {
    pub(super) const fn supports(self, scale: u32) -> bool {
        match self {
            Self::Direct => matches!(scale, 2 | 4 | 8),
            Self::NativeMean => matches!(scale, 2 | 4),
        }
    }
}

/// Presentation-only resampling of point-sampled textured draws in the
/// host-resolution raster: texture rectangles and the screen-space triangle
/// quads games also use for HUD art (WM2000's ATTITUDE bars are CI4 triangle
/// pairs, its timer digits are rectangles). Draws the game bilinear-filters
/// keep the hardware filter. Guest rasterization and single-sample draws
/// always sample exactly as the RDP does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PresentationSpriteFilter {
    /// The RDP's own point sample.
    #[default]
    Off = 0,
    /// Alpha-premultiplied bilinear over the four nearest texels.
    Smooth = 1,
    /// Edge-directed pixel-art filter: rounds genuine diagonal corners and
    /// leaves one-texel strokes intact.
    EdgeSmooth = 2,
    /// 2D-only edge-aware pixel-art upscaling (perceptual directional AA over
    /// 45-degree and 2:1 slopes with 90-degree corner preservation) applied
    /// strictly to 2D texture-rectangle draws; leaves 3D geometry untouched.
    Smart2d = 3,
}

impl PresentationSpriteFilter {
    const fn from_code(code: u64) -> Self {
        match code {
            1 => Self::Smooth,
            2 => Self::EdgeSmooth,
            3 => Self::Smart2d,
            _ => Self::Off,
        }
    }
}

/// Multisampling mode for the optional host-resolution (2×/4×/8×) 3D
/// presentation geometry raster. Guest RDRAM rasterization always stays
/// single-sampled and exact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PresentationMsaa {
    /// Single-sample (1×) host-resolution geometry raster (no hardware MSAA).
    Off = 1,
    /// 4× hardware multisample anti-aliasing resolved into the single-sample
    /// geometry color target.
    #[default]
    X4 = 0,
}

impl PresentationMsaa {
    pub const fn sample_count(self) -> u32 {
        match self {
            Self::Off => 1,
            Self::X4 => 4,
        }
    }

    const fn from_code(code: u64) -> Self {
        if code != 0 {
            Self::Off
        } else {
            Self::X4
        }
    }
}

/// Hardware anisotropic filtering level for the optional host-resolution
/// presentation path (`Off / 4x / 8x / 16x`). Guest RDRAM rasterization always
/// stays single-tap and exact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PresentationAnisotropy {
    /// Disabled (1× isotropic sampling; exact baseline).
    #[default]
    Off = 0,
    /// Up to 4× anisotropic filtering.
    X4 = 1,
    /// Up to 8× anisotropic filtering.
    X8 = 2,
    /// Up to 16× anisotropic filtering.
    X16 = 3,
}

impl PresentationAnisotropy {
    pub const fn clamp_value(self) -> u16 {
        match self {
            Self::Off => 1,
            Self::X4 => 4,
            Self::X8 => 8,
            Self::X16 => 16,
        }
    }

    const fn from_code(code: u64) -> Self {
        match code {
            1 => Self::X4,
            2 => Self::X8,
            3 => Self::X16,
            _ => Self::Off,
        }
    }

    /// Safe `wgpu::SamplerDescriptor::anisotropy_clamp` respecting device
    /// anisotropy limits and WebGPU's requirement that `anisotropy_clamp > 1`
    /// only pairs with linear mag/min/mipmap filtering.
    pub const fn effective_sampler_clamp(
        self,
        max_supported: u16,
        filter: PresentationTextureFilter,
    ) -> u16 {
        if matches!(filter, PresentationTextureFilter::Nearest) {
            return 1;
        }
        let max_supported = if max_supported == 0 { 1 } else { max_supported };
        let wanted = self.clamp_value();
        if wanted < max_supported {
            wanted
        } else {
            max_supported
        }
    }

    /// Safe maximum tap count for shader-side anisotropic TMEM sampling.
    /// Forces single-tap sampling under `Nearest` so Crisp Nearest stays crisp.
    pub const fn effective_shader_taps(
        self,
        max_supported: u16,
        filter: PresentationTextureFilter,
    ) -> u16 {
        if matches!(filter, PresentationTextureFilter::Nearest) {
            return 1;
        }
        let max_supported = if max_supported == 0 { 1 } else { max_supported };
        let wanted = self.clamp_value();
        if wanted < max_supported {
            wanted
        } else {
            max_supported
        }
    }
}

/// Texture filter mode for the optional host-resolution presentation path.
/// Guest RDRAM rasterization always follows the exact RDP `OtherMode` filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PresentationTextureFilter {
    /// Exact N64 hardware 3-point filtering (or point when requested by RDP).
    #[default]
    Authentic = 0,
    /// Crisp nearest-texel sampling.
    Nearest = 1,
    /// Smooth 4-tap bilinear filtering.
    Bilinear = 2,
}

impl PresentationTextureFilter {
    const fn from_code(code: u64) -> Self {
        match code {
            1 => Self::Nearest,
            2 => Self::Bilinear,
            _ => Self::Authentic,
        }
    }
}

/// Vertex and depth precision policy for the optional host-resolution HLE
/// geometry path. Guest RDRAM rasterization always stays exact N64 fixed-point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PresentationGeometryPrecision {
    /// Standard N64 11.2 / Q16.16 fixed-point vertices and RDP depth planes.
    #[default]
    Standard = 0,
    /// Sub-pixel `f32` vertex coordinates and full 32-bit float Z preserved
    /// from HLE GBI lowering into the host HD render pass.
    FloatVertex32BitZ = 1,
}

impl PresentationGeometryPrecision {
    const fn from_code(code: u64) -> Self {
        if code != 0 {
            Self::FloatVertex32BitZ
        } else {
            Self::Standard
        }
    }
}

/// Per-field presentation-only fidelity toggles captured atomically from one
/// [`PresentationGeometryControl`] stamp.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct PresentationFidelity {
    pub(crate) anisotropy: PresentationAnisotropy,
    pub(crate) texture_filter: PresentationTextureFilter,
    pub(crate) color_32bit: bool,
    pub(crate) geometry_precision: PresentationGeometryPrecision,
}

// Stamp layout:
// - bits 0..2: scale code (0 = off, 1 = 2x, 2 = 4x, 3 = 8x)
// - bit 2: compose mode (0 = Direct, 1 = NativeMean)
// - bits 3..5: sprite filter (0 = Off, 1 = Smooth, 2 = EdgeSmooth)
// - bit 5: MSAA (0 = 4x, 1 = off)
// - bit 6: VI de-blur (0 = off, 1 = on)
// - bits 7..9: anisotropic filtering (0 = Off, 1 = 4x, 2 = 8x, 3 = 16x)
// - bits 9..11: texture filter mode (0 = Authentic, 1 = Nearest, 2 = Bilinear)
// - bit 11: 32-bit color output / full-precision blend & compose (0 = off, 1 = on)
// - bit 12: high-precision HLE geometry (0 = Standard, 1 = FloatVertex32BitZ)
// - bits 13..15: widescreen mode (Classic, Wide, Ultra)
// - bits 15..64: monotonic generation counter. Any setting change bumps the
//   generation, so a value that toggles away and back never equals a stamp
//   captured before.
const STAMP_SCALE_MASK: u64 = 0b000_0011;
const STAMP_MODE_SHIFT: u32 = 2;
const STAMP_MODE_MASK: u64 = 1 << STAMP_MODE_SHIFT;
const STAMP_SPRITE_SHIFT: u32 = 3;
const STAMP_SPRITE_MASK: u64 = 0b11 << STAMP_SPRITE_SHIFT;
const STAMP_MSAA_SHIFT: u32 = 5;
const STAMP_MSAA_MASK: u64 = 1 << STAMP_MSAA_SHIFT;
const STAMP_VI_DEBLUR_SHIFT: u32 = 6;
const STAMP_VI_DEBLUR_MASK: u64 = 1 << STAMP_VI_DEBLUR_SHIFT;
const STAMP_WIDESCREEN_SHIFT: u32 = 13;
const STAMP_WIDESCREEN_MASK: u64 = 0b11 << STAMP_WIDESCREEN_SHIFT;
const STAMP_ANISO_SHIFT: u32 = 7;
const STAMP_ANISO_MASK: u64 = 0b11 << STAMP_ANISO_SHIFT;
const STAMP_TEX_FILTER_SHIFT: u32 = 9;
const STAMP_TEX_FILTER_MASK: u64 = 0b11 << STAMP_TEX_FILTER_SHIFT;
const STAMP_COLOR_32BIT_SHIFT: u32 = 11;
const STAMP_COLOR_32BIT_MASK: u64 = 1 << STAMP_COLOR_32BIT_SHIFT;
const STAMP_GEOM_PRECISION_SHIFT: u32 = 12;
const STAMP_GEOM_PRECISION_MASK: u64 = 1 << STAMP_GEOM_PRECISION_SHIFT;
const STAMP_SETTINGS_MASK: u64 = STAMP_SCALE_MASK
    | STAMP_MODE_MASK
    | STAMP_SPRITE_MASK
    | STAMP_MSAA_MASK
    | STAMP_VI_DEBLUR_MASK
    | STAMP_ANISO_MASK
    | STAMP_TEX_FILTER_MASK
    | STAMP_COLOR_32BIT_MASK
    | STAMP_GEOM_PRECISION_MASK
    | STAMP_WIDESCREEN_MASK;
const STAMP_GENERATION: u64 = STAMP_SETTINGS_MASK + 1;
const _: () = assert!(STAMP_SETTINGS_MASK == 0x7fff);

#[derive(Clone)]
pub struct PresentationGeometryControl(Arc<worker::Shared>);

impl Default for PresentationGeometryControl {
    fn default() -> Self {
        let shared = Arc::new(worker::Shared::default());
        let weak = Arc::downgrade(&shared);
        shared.texture_pack.set_on_override_ready(move || {
            if let Some(shared) = weak.upgrade() {
                shared.stamp.fetch_add(STAMP_GENERATION, Ordering::AcqRel);
            }
        });
        Self(shared)
    }
}

impl std::fmt::Debug for PresentationGeometryControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresentationGeometryControl")
            .field("stamp", &self.0.stamp.load(Ordering::Acquire))
            .finish()
    }
}

impl PresentationGeometryControl {
    /// Opaque settings revision used to invalidate raster jobs, including
    /// when a lazily decoded texture becomes available.
    pub fn raster_revision(&self) -> u64 {
        self.0.stamp.load(Ordering::Acquire)
    }

    /// Take the oldest finished result for this scene and settings.
    pub fn take_completed(&self) -> Option<fn64_render::PresentedPostViField> {
        self.0.take(None)
    }

    /// Nonblocking playback. Leave early results queued until their field is due.
    pub fn take_completed_for(
        &self,
        due: &fn64_render::PresentedPostViField,
    ) -> Option<fn64_render::PresentedPostViField> {
        self.0.take(Some(due))
    }

    /// Take the completed result for `due`, waiting up to `max_wait` ONLY if
    /// `due` is actively in flight on the presentation worker. Returns
    /// immediately when `due` is already queued or not running.
    pub fn take_completed_for_within(
        &self,
        due: &fn64_render::PresentedPostViField,
        max_wait: std::time::Duration,
    ) -> Option<fn64_render::PresentedPostViField> {
        self.0.take_within(Some(due), max_wait)
    }

    /// Most recent granular fallback diagnostic recorded by the presentation
    /// geometry offer/history/worker pipeline for side-panel inspection.
    pub fn last_fallback_diagnostic(&self) -> Option<PresentationFallbackDiagnostic> {
        self.0.last_fallback()
    }

    /// Successful GPU images published, including those still waiting for the window.
    pub fn finished_images(&self) -> u64 {
        self.0.finished_images.load(Ordering::Relaxed)
    }

    /// Successful images evicted because all finished slots were occupied.
    pub fn ready_overwrites(&self) -> u64 {
        self.0.ready_overwrites.load(Ordering::Relaxed)
    }

    /// Opt-in `FN64_GEOMETRY_TRACE` row for one shell playback selection.
    pub fn trace_select(row: GeometryTraceSelect) {
        trace::record_select(row)
    }

    pub fn trace_armed() -> bool {
        trace::armed()
    }

    /// Drain the opt-in trace. The shell calls this after its final counters.
    pub fn trace_flush() {
        trace::flush()
    }

    /// Bounded diagnostic wait for one exact native field. Playback uses `take_completed_for`.
    pub fn wait_for_field(
        &self,
        field: &fn64_render::PresentedPostViField,
        timeout: std::time::Duration,
    ) -> Result<fn64_render::PresentedPostViField, Refusal> {
        self.0.wait_for(field, timeout)
    }

    /// What a device passed to [`Self::attach_shared_device`] must support.
    pub fn shared_device_requirements() -> (wgpu::Features, wgpu::Limits) {
        crate::TrianglePipelineRenderer::shared_device_requirements()
    }

    /// Compose on a presenter's device so the presenter can sample results in
    /// place. Returns `false`, attaching nothing, when the worker has already
    /// opened its pipeline; its results then stay on its own device and are
    /// read back.
    #[must_use]
    pub fn attach_shared_device(
        &self,
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_info: wgpu::AdapterInfo,
    ) -> bool {
        self.attach_shared_device_inner(
            device,
            queue,
            adapter_info,
            None,
            GpuDeviceToken::mint(),
        )
    }

    /// Like [`Self::attach_shared_device`], supplying the owning adapter's
    /// [`wgpu::DownlevelCapabilities`] so `DownlevelFlags::ANISOTROPIC_FILTERING`
    /// is checked directly when opening the shared pipeline.
    #[must_use]
    pub fn attach_shared_device_with_downlevel(
        &self,
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_info: wgpu::AdapterInfo,
        downlevel: wgpu::DownlevelCapabilities,
    ) -> bool {
        self.attach_shared_device_inner(
            device,
            queue,
            adapter_info,
            Some(downlevel),
            GpuDeviceToken::mint(),
        )
    }

    /// Like [`Self::attach_shared_device_with_downlevel`], binding the
    /// caller's process-unique [`GpuDeviceToken`] so composed images can be
    /// verified against the caller's device without cross-instance `DeviceId`
    /// collisions.
    #[must_use]
    pub fn attach_shared_device_with_downlevel_and_token(
        &self,
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_info: wgpu::AdapterInfo,
        downlevel: wgpu::DownlevelCapabilities,
        device_token: GpuDeviceToken,
    ) -> bool {
        self.attach_shared_device_inner(device, queue, adapter_info, Some(downlevel), device_token)
    }

    fn attach_shared_device_inner(
        &self,
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_info: wgpu::AdapterInfo,
        downlevel: Option<wgpu::DownlevelCapabilities>,
        device_token: GpuDeviceToken,
    ) -> bool {
        let mut slot = self
            .0
            .shared_device
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.opened {
            return false;
        }
        slot.offered = Some(SharedDevice {
            device,
            queue,
            adapter_info,
            downlevel,
            device_token,
        });
        true
    }

    /// Diagnostic timing only: rasterize every job even when its draws match the cached image.
    pub fn disable_raster_reuse(&self) {
        self.0.raster_reuse_disabled.store(true, Ordering::Release);
    }

    /// Changing density invalidates every seed and draw accumulated at the old density.
    pub fn set_scale(&self, scale: Option<PresentationGeometryScale>) {
        let was_needed = self.hle_capture_needed();
        self.update_settings(STAMP_SCALE_MASK, scale.map_or(0, |value| value as u64));
        if was_needed != self.hle_capture_needed() {
            self.0
                .motion_capture_generation
                .fetch_add(1, Ordering::AcqRel);
        }
    }

    /// A mode change invalidates exactly as a density change does, so no
    /// image composed under the previous mode is delivered after it.
    pub fn set_compose_mode(&self, mode: PresentationComposeMode) {
        self.update_settings(STAMP_MODE_MASK, (mode as u64) << STAMP_MODE_SHIFT);
    }

    pub fn compose_mode(&self) -> PresentationComposeMode {
        stamp_mode(self.0.stamp.load(Ordering::Acquire))
    }

    /// A sprite-filter change invalidates cached rasters like a mode change.
    pub fn set_sprite_filter(&self, filter: PresentationSpriteFilter) {
        self.update_settings(STAMP_SPRITE_MASK, (filter as u64) << STAMP_SPRITE_SHIFT);
    }

    pub fn sprite_filter(&self) -> PresentationSpriteFilter {
        stamp_sprite_filter(self.0.stamp.load(Ordering::Acquire))
    }

    /// Changing MSAA invalidates cached presentation rasters like a scale change.
    pub fn set_msaa(&self, msaa: PresentationMsaa) {
        self.update_settings(STAMP_MSAA_MASK, (msaa as u64) << STAMP_MSAA_SHIFT);
    }

    pub fn msaa(&self) -> PresentationMsaa {
        stamp_msaa(self.0.stamp.load(Ordering::Acquire))
    }

    /// Presentation-only VI de-blur toggle: bypasses VI bilinear blur and
    /// softening filters on native scanout without affecting guest RDRAM.
    pub fn set_vi_deblur(&self, enabled: bool) {
        self.update_settings(
            STAMP_VI_DEBLUR_MASK,
            u64::from(enabled) << STAMP_VI_DEBLUR_SHIFT,
        );
    }

    pub fn vi_deblur(&self) -> bool {
        stamp_vi_deblur(self.0.stamp.load(Ordering::Acquire))
    }

    /// Presentation-only anisotropic filtering (`Off / 4x / 8x / 16x`).
    /// Live-switchable mid-frame; invalidates cached host rasters on change.
    pub fn set_anisotropy(&self, anisotropy: PresentationAnisotropy) {
        self.update_settings(STAMP_ANISO_MASK, (anisotropy as u64) << STAMP_ANISO_SHIFT);
    }

    pub fn anisotropy(&self) -> PresentationAnisotropy {
        stamp_anisotropy(self.0.stamp.load(Ordering::Acquire))
    }

    /// Presentation-only texture filter mode (`Authentic / Nearest / Bilinear`).
    /// Live-switchable mid-frame; invalidates cached host rasters on change.
    pub fn set_texture_filter(&self, filter: PresentationTextureFilter) {
        self.update_settings(
            STAMP_TEX_FILTER_MASK,
            (filter as u64) << STAMP_TEX_FILTER_SHIFT,
        );
    }

    pub fn texture_filter(&self) -> PresentationTextureFilter {
        stamp_texture_filter(self.0.stamp.load(Ordering::Acquire))
    }

    /// Presentation-only 32-bit color output precision (eliminates 5-bit blend
    /// weight quantization and integer pre-gamma compose truncation on the host
    /// HD path). Live-switchable mid-frame; invalidates cached host rasters.
    pub fn set_color_32bit(&self, enabled: bool) {
        self.update_settings(
            STAMP_COLOR_32BIT_MASK,
            u64::from(enabled) << STAMP_COLOR_32BIT_SHIFT,
        );
    }

    pub fn color_32bit(&self) -> bool {
        stamp_color_32bit(self.0.stamp.load(Ordering::Acquire))
    }

    /// Presentation-only high-precision HLE geometry toggle (`Standard` vs
    /// `FloatVertex32BitZ`). Live-switchable mid-frame; invalidates cached host
    /// rasters and flushes HLE provenance when toggling.
    pub fn set_geometry_precision(&self, precision: PresentationGeometryPrecision) {
        let was_needed = self.hle_capture_needed();
        self.update_settings(
            STAMP_GEOM_PRECISION_MASK,
            (precision as u64) << STAMP_GEOM_PRECISION_SHIFT,
        );
        if was_needed != self.hle_capture_needed() {
            self.0
                .motion_capture_generation
                .fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn geometry_precision(&self) -> PresentationGeometryPrecision {
        stamp_geometry_precision(self.0.stamp.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(crate) fn fidelity(&self) -> PresentationFidelity {
        stamp_fidelity(self.0.stamp.load(Ordering::Acquire))
    }

    /// True when HLE provenance capture is needed either for 120 Hz motion
    /// interpolation or for host-HD high-precision float vertex + 32-bit Z replay.
    pub(crate) fn hle_capture_needed(&self) -> bool {
        if self.motion_capture_enabled() {
            return true;
        }
        let stamp = self.0.stamp.load(Ordering::Acquire);
        (stamp & STAMP_SCALE_MASK) != 0
            && stamp_geometry_precision(stamp) == PresentationGeometryPrecision::FloatVertex32BitZ
    }

    /// Presentation-only True Widescreen 3D aspect policy (`4:3 Classic`,
    /// `16:9 Wide`, `21:9 Ultra`). Changing this bumps the stamp generation so
    /// cached presentation rasters from the previous aspect mode are discarded
    /// immediately with zero leaked GPU targets and zero simulation coupling.
    pub fn set_widescreen_mode(&self, mode: crate::hle::widescreen::PresentationWidescreenMode) {
        self.update_settings(
            STAMP_WIDESCREEN_MASK,
            (mode as u64) << STAMP_WIDESCREEN_SHIFT,
        );
        if mode.is_widened() {
            // Invalidate any queued/ready 4:3 motion interpolation slots so
            // widened presentation never collides with 120 Hz scratch endpoints.
            let _ = self.0.invalidate_motion();
        }
    }

    pub fn widescreen_mode(&self) -> crate::hle::widescreen::PresentationWidescreenMode {
        stamp_widescreen(self.0.stamp.load(Ordering::Acquire))
    }

    pub(in crate::production) fn has_hle_widescreen_entries(&self) -> bool {
        self.0.hle_widescreen_nonempty.load(Ordering::Acquire)
    }

    /// Blank the VI's horizontal guard bands in delivered post-VI fields and
    /// composed images. Guest memory, source fields and diagnostic fields
    /// keep every column.
    pub fn set_vi_edge_blanking(&self, enabled: bool) {
        if self.0.vi_edge_blanking.swap(enabled, Ordering::AcqRel) != enabled {
            self.bump_generation();
        }
    }

    pub fn vi_edge_blanking(&self) -> bool {
        self.0.vi_edge_blanking.load(Ordering::Acquire)
    }

    /// Opt-in HLE 3D transform provenance capture for Tier 4 120 Hz motion
    /// interpolation (default `false` — zero lowering overhead when off).
    /// Toggling capture bumps `motion_capture_generation` and advances ONLY
    /// the dedicated `motion_epoch` (never the ordinary-HD scene epoch) so
    /// stale motion slots are discarded immediately without starving ordinary HD.
    pub fn set_motion_capture_enabled(&self, enabled: bool) {
        let prev = self
            .0
            .motion_capture_enabled
            .swap(enabled, Ordering::AcqRel);
        if prev != enabled {
            self.0
                .motion_capture_generation
                .fetch_add(1, Ordering::AcqRel);
            let _ = self.0.invalidate_motion();
        }
    }

    pub fn motion_capture_enabled(&self) -> bool {
        self.0.motion_capture_enabled.load(Ordering::Acquire)
    }

    /// Current authoritative motion `SceneEpoch` shared by HLE provenance
    /// publication and the presentation geometry worker's motion slot queue.
    pub fn scene_epoch(&self) -> crate::interpolation::SceneEpoch {
        self.0.scene_epoch()
    }

    /// Ordinary-HD scene epoch counter (unchanged by motion-only invalidation).
    pub fn ordinary_scene_epoch(&self) -> u64 {
        self.0.ordinary_scene_epoch()
    }

    /// Advance BOTH ordinary-HD scene epoch and motion epoch (use ONLY on
    /// scale/device/ordinary-HD resets).
    pub fn invalidate_scene(&self) -> crate::interpolation::SceneEpoch {
        self.0.invalidate_scene()
    }

    /// Motion-only invalidation (toggle, suspend, pause/drawer/netplay/pressure):
    /// discards queued/ready motion slots and retained view samples WITHOUT
    /// touching ordinary-HD scene epoch, ordinary HD worker jobs, or committed
    /// HLE passes.
    pub fn invalidate_motion(&self) -> crate::interpolation::SceneEpoch {
        self.0.invalidate_motion()
    }

    /// Latest verified VI-associated HLE view samples (at most 2 distinct
    /// scenes) belonging to the current `SceneEpoch`, or empty when capture is
    /// disabled.
    pub fn latest_motion_samples(&self) -> Vec<Arc<crate::hle::provenance::HleViewSample>> {
        self.0.latest_motion_samples()
    }

    /// Update whether live 120 Hz interior sub-frame re-rendering is currently
    /// active (`SubframeInterpolationState::Active` ONLY after a real interior
    /// sample has been submitted).
    pub fn set_subframe_interpolation_state(
        &self,
        state: crate::interpolation::SubframeInterpolationState,
    ) {
        self.0.interpolation.set_subframe_interpolation_state(state);
    }

    /// Submit one replaceable 120 Hz motion scratch slot request to the
    /// presentation geometry worker. Rejects stale epochs immediately.
    pub fn submit_motion_slot(
        &self,
        request: MotionSlotRequest,
    ) -> Result<(), MotionRenderRefusal> {
        if self.widescreen_mode().is_widened() {
            return Err(MotionRenderRefusal::UnsupportedScaleOrMode);
        }
        let current_epoch = self.0.epoch();
        if request.slot_key.epoch != self.0.scene_epoch() {
            return Err(MotionRenderRefusal::StaleEpoch);
        }
        let job = worker::MotionJob {
            epoch: current_epoch,
            slot_key: request.slot_key,
            pair: request.pair,
            prev_sample: request.prev_sample,
            curr_sample: request.curr_sample,
            endpoints: request.endpoints,
            native: request.native,
            alpha: request.alpha,
            scale: request.scale,
            msaa: request.msaa,
            force_full_reconstruct: request.force_full_reconstruct,
        };
        self.0.submit_motion(job)?;
        let shared = Arc::clone(&self.0);
        self.0
            .ensure_worker_started(move || {
                (
                    Box::new(worker_renderer(shared)),
                    Box::new(gpu_compose::Submission::retire),
                )
            })
            .map_err(|err| MotionRenderRefusal::GpuRenderFailed(format!("{err:?}")))?;
        Ok(())
    }

    /// Non-blocking take of a completed motion scratch image matching
    /// `slot_key` and the current worker epoch.
    pub fn take_motion_slot(
        &self,
        slot_key: MotionSlotKey,
    ) -> Option<Result<Arc<GpuComposedImage>, MotionRenderRefusal>> {
        self.0.take_motion_slot(slot_key)
    }

    /// Jobs started while a previous submission still awaited retirement.
    #[doc(hidden)]
    pub fn unretired_reuses(&self) -> u64 {
        self.0.unretired_reuses.load(Ordering::Relaxed)
    }

    /// Bounded non-consuming wait until queued and running jobs finish GPU retirement
    /// (qualification and test synchronization only; never call on live window ticks).
    #[doc(hidden)]
    pub fn wait_until_worker_idle(&self, timeout: std::time::Duration) -> bool {
        self.0.wait_until_worker_idle(timeout)
    }

    /// Presentation-only target frame rate (`Native`, `30 Hz`, `60 Hz`, `120 Hz`)
    /// for host display pacing and camera/model/HUD transform interpolation
    /// between guest ticks.
    ///
    /// Owned exclusively by `PresentationInterpolationControl` (does not
    /// invalidate cached presentation rasters and never affects guest tick
    /// cadence, RDRAM, or `SimulationStateDigest`).
    pub fn set_frame_rate_target(&self, target: crate::interpolation::FrameRateTarget) {
        self.0.interpolation.set_frame_rate_target(target);
    }

    pub fn frame_rate_target(&self) -> crate::interpolation::FrameRateTarget {
        self.0.interpolation.frame_rate_target()
    }

    /// Snapshot the automatic [`crate::interpolation::FrameRateCompatibility`]
    /// diagnostic for the active frame-rate target.
    pub fn frame_rate_compatibility(&self) -> crate::interpolation::FrameRateCompatibility {
        self.0.interpolation.compatibility()
    }

    /// Presentation-only camera/model/HUD transform interpolation control.
    pub fn interpolation(&self) -> crate::interpolation::PresentationInterpolationControl {
        self.0.interpolation.clone()
    }

    /// Install or clear the active title's read-only transform interpolation hook.
    pub fn set_interpolation_hook(
        &self,
        hook: Option<Arc<dyn crate::interpolation::TransformInterpolationHook>>,
    ) -> Result<(), crate::interpolation::InterpolationError> {
        self.0.interpolation.set_hook(hook)
    }

    /// Capture camera, model, and HUD transforms from read-only guest RDRAM at
    /// committed guest tick `tick_ordinal` via any installed title hook.
    pub fn capture_guest_tick_transforms(
        &self,
        rdram: &[u8],
        tick_ordinal: u64,
    ) -> Result<
        Vec<crate::interpolation::InterpolationAlpha>,
        crate::interpolation::InterpolationError,
    > {
        self.0.interpolation.capture_guest_tick(rdram, tick_ordinal)
    }

    /// Presentation-only HD texture pack and async texture dumper handle.
    pub fn texture_pack(&self) -> crate::texture_pack::TexturePackControl {
        self.0.texture_pack.clone()
    }

    /// Configure HD texture override & dump directories, index overrides, and
    /// invalidate cached presentation rasters.
    pub fn configure_texture_pack(
        &self,
        config: crate::texture_pack::TexturePackConfig,
    ) -> Result<usize, crate::texture_pack::TexturePackError> {
        let count = self.0.texture_pack.configure(config)?;
        self.bump_generation();
        Ok(count)
    }

    /// Enable or disable Presentation-only HD texture replacement, invalidating
    /// cached presentation rasters when the state changes.
    pub fn set_texture_overrides_enabled(&self, enabled: bool) {
        if self.0.texture_pack.overrides_enabled() != enabled {
            self.0.texture_pack.set_overrides_enabled(enabled);
            self.bump_generation();
        }
    }

    pub fn texture_overrides_enabled(&self) -> bool {
        self.0.texture_pack.overrides_enabled()
    }

    /// Toggle Debug-mode asynchronous texture dumping off the render thread.
    pub fn set_texture_dump_enabled(
        &self,
        enabled: bool,
    ) -> Result<(), crate::texture_pack::TexturePackError> {
        let prev = self.0.texture_pack.dump_enabled();
        self.0.texture_pack.set_dump_enabled(enabled)?;
        if prev != enabled {
            self.bump_generation();
        }
        Ok(())
    }

    pub fn texture_dump_enabled(&self) -> bool {
        self.0.texture_pack.dump_enabled()
    }

    /// Re-scan the configured override directory and invalidate cached GPU
    /// textures and presentation rasters on success.
    pub fn reload_texture_pack(&self) -> Result<usize, crate::texture_pack::TexturePackError> {
        let count = self.0.texture_pack.reload_overrides()?;
        self.bump_generation();
        Ok(count)
    }

    /// Stage and validate `dir` off-lock for a later atomic generation swap.
    pub fn stage_texture_pack_dir(
        &self,
        dir: &std::path::Path,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        allow_missing: bool,
    ) -> Result<crate::texture_pack::StagedTexturePack, crate::texture_pack::TexturePackError> {
        self.0
            .texture_pack
            .stage_override_dir(dir, cancel, allow_missing)
    }

    /// Atomically commit a staged texture pack and invalidate cached GPU
    /// textures and presentation rasters ONLY on success.
    pub fn commit_staged_texture_pack(
        &self,
        staged: crate::texture_pack::StagedTexturePack,
    ) -> Result<crate::texture_pack::TexturePackScanReport, crate::texture_pack::TexturePackError>
    {
        let report = self.0.texture_pack.commit_staged(staged)?;
        self.bump_generation();
        Ok(report)
    }

    /// Atomically commit a staged texture pack only if `cancel` is unset,
    /// invalidating cached GPU textures and presentation rasters ONLY on
    /// success.
    pub fn commit_staged_texture_pack_if_not_canceled(
        &self,
        staged: crate::texture_pack::StagedTexturePack,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<crate::texture_pack::TexturePackScanReport, crate::texture_pack::TexturePackError>
    {
        let report = self
            .0
            .texture_pack
            .commit_staged_if_not_canceled(staged, cancel)?;
        self.bump_generation();
        Ok(report)
    }

    /// Atomically commit a staged texture pack ONLY if `cancel` is unset, the
    /// session is not pinned against hot replacement, AND `overrides_generation`
    /// still matches `expected_generation`. Preserves presentation invalidation
    /// strictly on success.
    pub fn commit_staged_texture_pack_if_generation(
        &self,
        staged: crate::texture_pack::StagedTexturePack,
        expected_generation: u64,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<crate::texture_pack::TexturePackScanReport, crate::texture_pack::TexturePackError>
    {
        let report = self.0.texture_pack.commit_staged_if_generation(
            staged,
            expected_generation,
            cancel,
        )?;
        self.bump_generation();
        Ok(report)
    }

    pub fn tile_observation_revision(&self) -> u64 {
        self.0.texture_pack.tile_observation_revision()
    }

    pub fn tile_observations_snapshot(&self) -> crate::texture_pack::TileObservationSnapshot {
        self.0.texture_pack.tile_observations_snapshot()
    }

    pub fn set_texture_hot_replacement_pinned(&self, pinned: bool) {
        self.0.texture_pack.set_hot_replacement_pinned(pinned);
    }

    pub fn texture_hot_replacement_pinned(&self) -> bool {
        self.0.texture_pack.hot_replacement_pinned()
    }

    pub fn texture_pack_diagnostics(&self) -> crate::texture_pack::TexturePackDiagnostics {
        self.0.texture_pack.diagnostics()
    }

    pub fn texture_pack_diagnostics_revision(&self) -> u64 {
        self.0.texture_pack.diagnostics_revision()
    }

    pub fn texture_pack_loaded_override_count(&self) -> usize {
        self.0.texture_pack.loaded_override_count()
    }

    pub fn wait_for_boot_texture_staging(&self, timeout: std::time::Duration) -> bool {
        self.0.texture_pack.wait_for_boot_staging(timeout)
    }

    pub fn texture_pack_stats(&self) -> crate::texture_pack::TexturePackStats {
        self.0.texture_pack.stats()
    }

    pub fn flush_texture_dumps(&self, timeout: std::time::Duration) -> bool {
        self.0.texture_pack.flush_dumps(timeout)
    }

    pub fn wait_for_pending_texture_overrides(&self, timeout: std::time::Duration) -> bool {
        self.0.texture_pack.wait_for_pending_overrides(timeout)
    }

    pub(super) fn bump_generation(&self) {
        self.0.stamp.fetch_add(STAMP_GENERATION, Ordering::AcqRel);
    }

    fn update_settings(&self, mask: u64, code: u64) {
        let mut current = self.0.stamp.load(Ordering::Acquire);
        while current & mask != code {
            let next = (current & !STAMP_SETTINGS_MASK).wrapping_add(STAMP_GENERATION)
                | (current & STAMP_SETTINGS_MASK & !mask)
                | code;
            match self.0.stamp.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }
}

fn stamp_sprite_filter(stamp: u64) -> PresentationSpriteFilter {
    PresentationSpriteFilter::from_code((stamp & STAMP_SPRITE_MASK) >> STAMP_SPRITE_SHIFT)
}

fn stamp_mode(stamp: u64) -> PresentationComposeMode {
    if stamp & STAMP_MODE_MASK != 0 {
        PresentationComposeMode::NativeMean
    } else {
        PresentationComposeMode::Direct
    }
}

fn stamp_msaa(stamp: u64) -> PresentationMsaa {
    PresentationMsaa::from_code((stamp & STAMP_MSAA_MASK) >> STAMP_MSAA_SHIFT)
}

fn stamp_vi_deblur(stamp: u64) -> bool {
    (stamp & STAMP_VI_DEBLUR_MASK) != 0
}

fn stamp_anisotropy(stamp: u64) -> PresentationAnisotropy {
    PresentationAnisotropy::from_code((stamp & STAMP_ANISO_MASK) >> STAMP_ANISO_SHIFT)
}

fn stamp_texture_filter(stamp: u64) -> PresentationTextureFilter {
    PresentationTextureFilter::from_code((stamp & STAMP_TEX_FILTER_MASK) >> STAMP_TEX_FILTER_SHIFT)
}

fn stamp_color_32bit(stamp: u64) -> bool {
    (stamp & STAMP_COLOR_32BIT_MASK) != 0
}

fn stamp_geometry_precision(stamp: u64) -> PresentationGeometryPrecision {
    PresentationGeometryPrecision::from_code(
        (stamp & STAMP_GEOM_PRECISION_MASK) >> STAMP_GEOM_PRECISION_SHIFT,
    )
}

fn stamp_fidelity(stamp: u64) -> PresentationFidelity {
    PresentationFidelity {
        anisotropy: stamp_anisotropy(stamp),
        texture_filter: stamp_texture_filter(stamp),
        color_32bit: stamp_color_32bit(stamp),
        geometry_precision: stamp_geometry_precision(stamp),
    }
}

fn stamp_widescreen(stamp: u64) -> crate::hle::widescreen::PresentationWidescreenMode {
    crate::hle::widescreen::PresentationWidescreenMode::from_code(
        (stamp & STAMP_WIDESCREEN_MASK) >> STAMP_WIDESCREEN_SHIFT,
    )
}

pub(super) struct SharedDevice {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter_info: wgpu::AdapterInfo,
    downlevel: Option<wgpu::DownlevelCapabilities>,
    device_token: GpuDeviceToken,
}

/// A presenter's device, adopted when the worker opens its pipeline. Once the
/// pipeline is open the device it runs on is fixed.
#[derive(Default)]
pub(super) struct DeviceSlot {
    opened: bool,
    offered: Option<SharedDevice>,
}

/// Preparation state: member plans and prepared draws not yet published.
/// It travels with the backend onto the raw-DPC worker and is never read
/// by VI presentation.
#[derive(Default)]
pub(super) struct LiveGeometry {
    control: PresentationGeometryControl,
    stamp: Option<u64>,
    pub(super) single: Option<MemberPlan>,
    pending: HashMap<SubmissionIdentity, PreparedGeometry>,
}

/// Published state that VI presentation offers from. Only publication and
/// presentation on the emulation thread touch it, so a retrace sees the same
/// banks whether or not a raw-DPC batch is executing.
pub(super) struct CommittedGeometry {
    control: PresentationGeometryControl,
    stamp: Option<u64>,
    histories: Histories,
    hle_provenance: crate::hle::provenance::HleProvenanceStore,
    hle_widescreen: crate::hle::widescreen::HleWidescreenStore,
    /// True monotonic VI field/retrace ordinal advanced on EVERY VI retrace
    /// (including blanked, skipped, Source-mode, and unassociated fields).
    vi_retrace_ordinal: u64,
    /// Tracks `Shared::motion_capture_generation` so toggling capture off/on
    /// immediately clears stale provenance and bumps scene epoch.
    observed_capture_generation: u64,
    last_refusal: Refusal,
    last_diagnostic: PresentationFallbackDiagnostic,
    previous_eligible: bool,
}

fn requested_scale(
    control: &PresentationGeometryControl,
) -> Option<(u64, PresentationGeometryScale)> {
    let stamp = control.0.stamp.load(Ordering::Acquire);
    let scale = match stamp & STAMP_SCALE_MASK {
        1 => PresentationGeometryScale::X2,
        2 => PresentationGeometryScale::X4,
        3 => PresentationGeometryScale::X8,
        _ => return None,
    };
    Some((stamp, scale))
}

impl LiveGeometry {
    pub(super) fn control(&self) -> PresentationGeometryControl {
        self.control.clone()
    }
    pub(super) fn requested(&self) -> Option<(u64, PresentationGeometryScale)> {
        requested_scale(&self.control)
    }
    /// The committed half bound to this preparation's control.
    pub(super) fn committed(&self) -> CommittedGeometry {
        CommittedGeometry {
            control: self.control.clone(),
            stamp: None,
            histories: Histories::default(),
            hle_provenance: crate::hle::provenance::HleProvenanceStore::new(),
            hle_widescreen: crate::hle::widescreen::HleWidescreenStore::new(),
            vi_retrace_ordinal: 0,
            observed_capture_generation: self
                .control
                .0
                .motion_capture_generation
                .load(Ordering::Acquire),
            last_refusal: Refusal::default(),
            last_diagnostic: PresentationFallbackDiagnostic::AwaitingPublishedTarget,
            previous_eligible: false,
        }
    }
}

fn rgba16_clear_seed(key: ColorTargetKey, color: crate::FillColor) -> Vec<u8> {
    let word = color.value().to_be_bytes();
    let row = (0..key.extent().width())
        .flat_map(|x| {
            if x % 2 == 0 {
                [word[0], word[1]]
            } else {
                [word[2], word[3]]
            }
        })
        .collect::<Vec<_>>();
    row.repeat(key.extent().height() as usize)
}

pub(super) struct PreparedMember(SubmissionIdentity, PreparedGeometry);

struct PreparedGeometry {
    plan: MemberPlan,
    inputs: Arc<DrawInputs>,
}

/// One packet's draws. Adjacent draws sharing a TMEM image share its index.
struct DrawInputs {
    triangles: Vec<RetrievedTriangleDraw>,
    images: Vec<TmemGpuProjection>,
    image: Vec<u32>,
    tiles: Vec<Option<Arc<DrawTiles>>>,
    raw_triangles: Vec<Option<crate::raw_dpc::RawTriangle>>,
    high_precision_vertices: Vec<Option<[crate::targets::RasterVertex; 3]>>,
}

impl DrawInputs {
    fn new(
        triangles: Vec<RetrievedTriangleDraw>,
        tmem: &[TmemGpuProjection],
        tiles: Vec<Option<Arc<DrawTiles>>>,
        raw_triangles: Vec<Option<crate::raw_dpc::RawTriangle>>,
        high_precision_vertices: Vec<Option<[crate::targets::RasterVertex; 3]>>,
    ) -> Self {
        let mut images: Vec<TmemGpuProjection> = Vec::new();
        let image = tmem
            .iter()
            .map(|projection| {
                if images.last() != Some(projection) {
                    images.push(*projection);
                }
                images.len() as u32 - 1
            })
            .collect();
        Self {
            triangles,
            images,
            image,
            tiles,
            raw_triangles,
            high_precision_vertices,
        }
    }

    fn untextured(triangles: Vec<RetrievedTriangleDraw>) -> Self {
        Self {
            image: vec![0; triangles.len()],
            tiles: vec![None; triangles.len()],
            raw_triangles: vec![None; triangles.len()],
            high_precision_vertices: vec![None; triangles.len()],
            images: vec![host_draw::BLANK_TMEM],
            triangles,
        }
    }
}

struct WidescreenJobPayload {
    aspect: crate::hle::widescreen::PresentationWidescreenMode,
    pass: Arc<crate::hle::widescreen::WidescreenReplayPass>,
}

struct PublishedGeometry {
    key: ColorTargetKey,
    generation: u64,
    endpoint_key: worker::MotionEndpointKey,
    scale: PresentationGeometryScale,
    mode: PresentationComposeMode,
    seed: Arc<Vec<u8>>,
    cleared_by_rdp: bool,
    lineage: Arc<replay::Lineage>,
    draws: Arc<Vec<Op>>,
    widescreen: Option<WidescreenJobPayload>,
}

/// 8x of a 480x240 target is 3840x1920. The presentation status reduce
/// packs a pixel index below 2^24, which this bound keeps clear.
const MAX_RASTER_PIXELS: u64 = 4096 * 2048;
const _: () = assert!(MAX_RASTER_PIXELS < 1 << 24);

fn extents(
    key: ColorTargetKey,
    scale: PresentationGeometryScale,
) -> Option<(TriangleTargetExtent, TriangleTargetExtent)> {
    let guest = TriangleTargetExtent {
        width: key.extent().width(),
        height: key.extent().height(),
    };
    let factor = scale.factor();
    let high = TriangleTargetExtent {
        width: guest.width.checked_mul(factor)?,
        height: guest.height.checked_mul(factor)?,
    };
    (u64::from(high.width) * u64::from(high.height) <= MAX_RASTER_PIXELS).then_some((guest, high))
}

fn complete_fill(key: ColorTargetKey, writes: &[CompletedWrite]) -> bool {
    let mut ranges = Vec::with_capacity(writes.len());
    for write in writes {
        let ResourceRegion::Rdram {
            resource: fn64_render_ir::RdramResource::ColorFramebuffer,
            range,
        } = write.access().region()
        else {
            return false;
        };
        if range.start().get() < key.address().get()
            || range.end() > key.range().end()
            || range.len() != write.byte_count()
        {
            return false;
        }
        ranges.push((range.start().get(), range.end()));
    }
    ranges.sort_unstable();
    let mut cursor = key.address().get();
    for (start, end) in ranges {
        if start > cursor {
            return false;
        }
        cursor = cursor.max(end);
    }
    cursor == key.range().end()
}

impl LiveGeometry {
    pub(super) fn sync(&mut self) -> Option<(u64, PresentationGeometryScale)> {
        let request = self.requested();
        let stamp = request.map(|(stamp, _)| stamp);
        if self.stamp != stamp {
            self.single = None;
            self.pending.clear();
            self.stamp = stamp;
        }
        request
    }

    pub(super) fn prepare<'a>(
        &self,
        plan: Option<MemberPlan>,
        submission: SubmissionIdentity,
        triangles: Cow<'a, [RetrievedTriangleDraw]>,
        tmem: Option<Cow<'a, [TmemGpuProjection]>>,
    ) -> Option<PreparedMember> {
        let plan = plan?;
        let (stamp, _) = self.requested()?;
        if plan.stamp != stamp {
            trace::producer(&submission, trace::Kind::StalePlan, None, plan.stamp, stamp);
            return None;
        }
        if plan.is_empty() {
            // Retain validly planned zero-step packets (e.g. off-scissor draws)
            // so `CommittedGeometry::publish` distinguishes them from truly
            // unprepared packets instead of dropping the target's HD bank.
            trace::producer(&submission, trace::Kind::EmptyPlan, None, plan.stamp, stamp);
            return Some(PreparedMember(
                submission,
                PreparedGeometry {
                    plan,
                    inputs: Arc::new(DrawInputs::new(
                        Vec::new(),
                        &[],
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    )),
                },
            ));
        }
        let inputs = if plan.draws() {
            let Some(tmem) = tmem.filter(|tiles| {
                triangles.len() == plan.triangles() && tiles.len() == triangles.len()
            }) else {
                trace::producer(
                    &submission,
                    trace::Kind::MissingInput,
                    None,
                    plan.triangles() as u64,
                    triangles.len() as u64,
                );
                return None;
            };
            let raw_tris = plan.raw_triangles();
            let tri_count = triangles.len();
            DrawInputs::new(
                triangles.into_owned(),
                &tmem,
                plan.tiles(),
                raw_tris,
                vec![None; tri_count],
            )
        } else {
            DrawInputs::new(Vec::new(), &[], Vec::new(), Vec::new(), Vec::new())
        };
        trace::producer(
            &submission,
            trace::Kind::Prepared,
            None,
            plan.triangles() as u64,
            trace::NONE,
        );
        Some(PreparedMember(
            submission,
            PreparedGeometry {
                plan,
                inputs: Arc::new(inputs),
            },
        ))
    }

    pub(super) fn accept(&mut self, members: impl IntoIterator<Item = PreparedMember>) {
        self.pending
            .extend(members.into_iter().map(|PreparedMember(id, op)| (id, op)));
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(super) fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

impl CommittedGeometry {
    fn sync(&mut self) -> Option<(u64, PresentationGeometryScale)> {
        let request = requested_scale(&self.control);
        let stamp = request.map(|(stamp, _)| stamp);
        if self.stamp != stamp {
            // Changing density (or toggling HD off/on) invalidates every seed
            // and draw accumulated at the old density (matching `set_scale`).
            // Preserve committed guest histories across same-scale fidelity and
            // mode toggles so live changes re-raster without flashing 1x native.
            let scale_changed = self.stamp.map(|s| s & STAMP_SCALE_MASK)
                != stamp.map(|s| s & STAMP_SCALE_MASK);
            if scale_changed {
                self.histories.clear();
            }
            let epoch = self.control.0.invalidate_scene();
            self.hle_provenance.sync_epoch(epoch);
            self.last_refusal = Refusal::AwaitingPublishedTarget;
            self.last_diagnostic = PresentationFallbackDiagnostic::AwaitingPublishedTarget;
            self.stamp = stamp;
        }
        request
    }

    pub(in crate::production) fn publish_hle_pass(
        &mut self,
        pending: crate::hle::provenance::PendingHlePass,
        committed_target_bytes: Arc<Vec<u8>>,
    ) -> u64 {
        let _ = self.sync();
        self.sync_capture_generation();
        for range in &pending.touched_ranges {
            self.histories.invalidate_overlapping(*range);
        }
        self.hle_provenance
            .publish_committed(pending, committed_target_bytes)
    }

    pub(in crate::production) fn can_append_hle_widescreen_overlay(
        &self,
        pending: &crate::hle::widescreen::PendingWidescreenPass,
    ) -> bool {
        self.hle_widescreen.can_append_overlay(pending)
    }

    pub(in crate::production) fn publish_hle_widescreen_pass(
        &mut self,
        pending: crate::hle::widescreen::PendingWidescreenPass,
        committed_target_bytes: Arc<Vec<u8>>,
    ) {
        let _ = self.sync();
        for range in &pending.touched_ranges {
            self.histories.invalidate_overlapping(*range);
        }
        self.hle_widescreen
            .publish_committed(pending, committed_target_bytes);
        self.control
            .0
            .hle_widescreen_nonempty
            .store(!self.hle_widescreen.is_empty(), Ordering::Release);
    }

    pub(in crate::production) fn invalidate_hle_widescreen_overlapping(
        &mut self,
        range: fn64_render_ir::PhysicalRange,
    ) {
        self.hle_widescreen.invalidate_overlapping_range(range);
        self.control
            .0
            .hle_widescreen_nonempty
            .store(!self.hle_widescreen.is_empty(), Ordering::Release);
    }

    pub(in crate::production) fn clear_hle_widescreen(&mut self) {
        self.hle_widescreen.clear();
        self.control
            .0
            .hle_widescreen_nonempty
            .store(false, Ordering::Release);
    }

    pub(in crate::production) fn sync_capture_generation(&mut self) {
        let shared_epoch = self.control.0.scene_epoch();
        let gen = self
            .control
            .0
            .motion_capture_generation
            .load(Ordering::Acquire);
        if !self.control.hle_capture_needed() {
            self.observed_capture_generation = gen;
            if !self.hle_provenance.is_empty() {
                self.hle_provenance.clear();
            }
            self.hle_provenance.sync_epoch(shared_epoch);
            return;
        }
        self.hle_provenance.sync_epoch(shared_epoch);
        if self.observed_capture_generation != gen {
            self.observed_capture_generation = gen;
            self.hle_provenance.clear_motion_samples();
            self.hle_provenance.sync_epoch(self.control.0.scene_epoch());
        }
    }

    /// Advance the true monotonic VI retrace ordinal on every VI field
    /// (including blanked, skipped, Source-mode, and unassociated fields).
    pub(in crate::production) fn advance_vi_retrace(
        &mut self,
    ) -> crate::interpolation::scene::RetraceOrdinal {
        self.vi_retrace_ordinal = self.vi_retrace_ordinal.wrapping_add(1);
        crate::interpolation::scene::RetraceOrdinal::new(self.vi_retrace_ordinal)
    }

    pub(in crate::production) fn invalidate_hle_overlapping(
        &mut self,
        range: fn64_render_ir::PhysicalRange,
    ) {
        self.hle_provenance.invalidate_overlapping_range(range);
    }

    pub(in crate::production) fn record_hle_fallback(&mut self, clear_passes: bool) {
        self.hle_provenance.record_lle_or_failure(clear_passes);
    }

    pub(in crate::production) fn clear_hle_provenance(&mut self) {
        self.hle_provenance.clear();
    }

    #[cfg(test)]
    pub(in crate::production) fn hle_committed_pass_count(&self) -> usize {
        self.hle_provenance.committed_pass_count()
    }

    #[cfg(test)]
    pub(in crate::production) fn hle_retained_view_samples(
        &self,
    ) -> Vec<Arc<crate::hle::provenance::HleViewSample>> {
        self.hle_provenance.retained_samples().to_vec()
    }

    fn control(&self) -> PresentationGeometryControl {
        self.control.clone()
    }

    pub(in crate::production) fn vi_deblur(&self) -> bool {
        self.control.vi_deblur()
    }

    pub(in crate::production) fn vi_edge_blanking(&self) -> bool {
        self.control.vi_edge_blanking()
    }

    /// Move `submission`'s prepared member out of `preparation` and fold it
    /// into the published histories. `targets` holds every color target the
    /// packet published with the generations it advanced, the final one last.
    pub(super) fn publish(
        &mut self,
        preparation: &mut LiveGeometry,
        submission: SubmissionIdentity,
        targets: &[(&ResidentColorTarget, u64)],
        writes: &[CompletedWrite],
    ) {
        if preparation.sync().is_none() || self.sync().is_none() {
            return;
        }
        let packet = preparation.pending.remove(&submission).filter(|packet| {
            // A complete clear restarts a history, so its commit must agree.
            let &[(only, _)] = targets else { return true };
            packet
                .plan
                .clears_only(only.key())
                .is_none_or(|clears| !clears)
                || complete_fill(only.key(), writes)
        });
        let targets = targets
            .iter()
            .map(|(resident, advanced)| {
                let bytes = resident
                    .try_device_bytes()
                    .expect("publish_raw_dpc materialized deferred resident before geometry.publish")
                    .device_bytes()
                    .to_vec();
                (
                    resident.key(),
                    resident.generation().get(),
                    *advanced,
                    Arc::new(bytes),
                )
            })
            .collect();
        if let Err(loss) = self.histories.commit(
            &submission,
            packet.as_ref().map(|packet| (&packet.plan, &packet.inputs)),
            targets,
        ) {
            self.last_refusal = Refusal::UnsupportedTask;
            self.last_diagnostic = PresentationFallbackDiagnostic::from_loss(loss);
        }
    }

    /// A packet that published no color target changed no pixel.
    pub(super) fn finish_unpublished(
        &mut self,
        preparation: &mut LiveGeometry,
        submission: SubmissionIdentity,
    ) {
        trace::producer(
            &submission,
            trace::Kind::NoColorTarget,
            None,
            trace::NONE,
            trace::NONE,
        );
        preparation.pending.remove(&submission);
    }
}

/// A seed whose every guest pixel is one color is cleared on the device.
fn uniform_seed(bank: &PublishedGeometry) -> Option<[u8; 4]> {
    let key = bank.key;
    let bpp = key.format().bytes_per_pixel() as usize;
    let mut pixels = bank.seed.chunks_exact(bpp);
    let first = pixels.next()?;
    if !pixels.all(|pixel| pixel == first) {
        return None;
    }
    Some(match key.format() {
        crate::ColorTargetFormat::Index8 => [first[0], first[0], first[0], 255],
        crate::ColorTargetFormat::Rgba16 => {
            fn64_render::presented_rgba5551_to_rgba8888(u16::from_be_bytes([first[0], first[1]]))
        }
        crate::ColorTargetFormat::Rgba32 => [first[0], first[1], first[2], first[3]],
    })
}

fn expand_widescreen_seed(
    bank: &PublishedGeometry,
    layout: crate::hle::widescreen::WidescreenCanvasLayout,
    scale: u32,
) -> Vec<u8> {
    let key = bank.key;
    let bpp = key.format().bytes_per_pixel() as usize;
    let guest_w = key.extent().width() as usize;
    let guest_h = key.extent().height() as usize;
    let wide_w = layout.wide_width as usize;
    let pad_px = layout.pad_left as usize * scale as usize;
    let wide_row_bytes = wide_w * scale as usize * 4;
    let mut seed = vec![0u8; wide_row_bytes * guest_h * scale as usize];
    for (gy, row) in bank.seed.chunks_exact(guest_w * bpp).enumerate() {
        let base_row = gy * scale as usize * wide_row_bytes;
        // Fill opaque black alpha across the extended wings so unseeded wing
        // pixels stay cleanly black with alpha 255.
        for x in 0..(wide_w * scale as usize) {
            seed[base_row + x * 4 + 3] = 255;
        }
        for (gx, px) in row.chunks_exact(bpp).enumerate() {
            let color = match key.format() {
                crate::ColorTargetFormat::Index8 => [px[0], px[0], px[0], 255],
                crate::ColorTargetFormat::Rgba16 => {
                    fn64_render::presented_rgba5551_to_rgba8888(u16::from_be_bytes([px[0], px[1]]))
                }
                crate::ColorTargetFormat::Rgba32 => [px[0], px[1], px[2], px[3]],
            };
            let dst_x = pad_px + gx * scale as usize;
            for sx in 0..scale as usize {
                let off = base_row + (dst_x + sx) * 4;
                seed[off..off + 4].copy_from_slice(&color);
            }
        }
        for sy in 1..scale as usize {
            let dst_row = base_row + sy * wide_row_bytes;
            seed.copy_within(base_row..base_row + wide_row_bytes, dst_row);
        }
    }
    seed
}

fn expand_seed(bank: &PublishedGeometry, scale: u32) -> Vec<u8> {
    let key = bank.key;
    let bpp = key.format().bytes_per_pixel() as usize;
    let mut seed = Vec::with_capacity(key.extent().pixels() as usize * (scale as usize).pow(2) * 4);
    for row in bank.seed.chunks_exact(key.extent().width() as usize * bpp) {
        let start = seed.len();
        for px in row.chunks_exact(bpp) {
            let color = match key.format() {
                crate::ColorTargetFormat::Index8 => [px[0], px[0], px[0], 255],
                crate::ColorTargetFormat::Rgba16 => {
                    fn64_render::presented_rgba5551_to_rgba8888(u16::from_be_bytes([px[0], px[1]]))
                }
                crate::ColorTargetFormat::Rgba32 => [px[0], px[1], px[2], px[3]],
            };
            for _ in 0..scale {
                seed.extend_from_slice(&color)
            }
        }
        let end = seed.len();
        for _ in 1..scale {
            seed.extend_from_within(start..end)
        }
    }
    seed
}

/// Maximum share of sampled guest pixels (numerator / denominator = 1 / 4,
/// i.e. 25%) that a CPU/RDRAM partial overlay (e.g. HUD/text/debug banner)
/// may modify while still compositing over the upscaled 3D geometry. Beyond
/// this bound we fail closed to 1x native (`GuestFramebufferChanged`).
const MAX_CPU_OVERLAY_NUMERATOR: u32 = 1;
const MAX_CPU_OVERLAY_DENOMINATOR: u32 = 4;

enum FramebufferMatch {
    Exact,
    PartialCpuOverlay {
        dirty_words: Arc<Vec<u32>>,
    },
    Changed {
        dirty_pixels: u32,
        sampled_pixels: u32,
    },
}

fn physical_bytes_match(
    key: ColorTargetKey,
    rows: std::ops::Range<u32>,
    bytes: &[u8],
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
) -> bool {
    if key.range().end() as usize > memory.len() || key.range().len() as usize != bytes.len() {
        return false;
    }
    let stride = key.extent().width() * key.format().bytes_per_pixel();
    let start = key.address().get() + rows.start * stride;
    let bytes = &bytes[(rows.start * stride) as usize..(rows.end * stride) as usize];
    if start.is_multiple_of(4) && bytes.len().is_multiple_of(4) {
        bytes.chunks_exact(4).enumerate().all(|(i, b)| {
            memory.read_u32(fn64_runtime::RdramAddr::from_offset(start + i as u32 * 4))
                == u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    } else {
        bytes.iter().enumerate().all(|(i, b)| {
            memory.read_u8(fn64_runtime::RdramAddr::from_offset(start + i as u32)) == *b
        })
    }
}

/// Compare the VI-sampled rectangle (`rows` x `cols`) of `key` in live guest
/// RDRAM against `bytes` (the RDP's last published target bytes).
///
/// - Fast path: word-by-word equality with zero allocations (`Exact`).
/// - Bounded partial CPU edits (<= 25% of sampled pixels): records a 1-bit-per-
///   guest-pixel dirty mask so GPU compose preserves live native VI pixels on
///   CPU-written regions (`PartialCpuOverlay`).
/// - Larger overwrites (> 25% of sampled pixels) or invalid bounds: fails
///   closed (`Changed`).
fn classify_physical_framebuffer_match(
    key: ColorTargetKey,
    rows: std::iter::StepBy<std::ops::Range<u32>>,
    cols: std::ops::Range<u32>,
    bytes: &[u8],
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
) -> FramebufferMatch {
    if key.range().end() as usize > memory.len() || key.range().len() as usize != bytes.len() {
        return FramebufferMatch::Changed {
            dirty_pixels: 0,
            sampled_pixels: 0,
        };
    }
    let width = key.extent().width();
    let height = key.extent().height();
    let bpp = key.format().bytes_per_pixel();
    let row_stride = width * bpp;
    let base = key.address().get();
    let sampled_rows = rows.len() as u32;
    let sampled_cols = cols.end.saturating_sub(cols.start);
    let sampled_pixels = sampled_rows.saturating_mul(sampled_cols);
    if sampled_pixels == 0 {
        return FramebufferMatch::Exact;
    }

    if cols.start == 0
        && cols.end == width
        && rows
            .clone()
            .all(|row| physical_bytes_match(key, row..row + 1, bytes, memory))
    {
        return FramebufferMatch::Exact;
    }

    // Slow path: pixel-exact diff over the sampled rectangle with early exit
    // once dirty pixels exceed the partial CPU overlay budget.
    let max_dirty = (u64::from(sampled_pixels) * u64::from(MAX_CPU_OVERLAY_NUMERATOR)
        / u64::from(MAX_CPU_OVERLAY_DENOMINATOR)) as u32;
    let total_pixels = (width as usize).saturating_mul(height as usize);
    let mut dirty_words: Option<Vec<u32>> = None;
    let mut dirty_pixels = 0u32;

    for row in rows {
        let row_byte_base = row * row_stride;
        let row_rdram_base = base + row_byte_base;
        let row_pixel_base = (row * width) as usize;
        for col in cols.clone() {
            let byte_off = (row_byte_base + col * bpp) as usize;
            let addr = row_rdram_base + col * bpp;
            let differs = match bpp {
                2 => {
                    let expected = u16::from_be_bytes([bytes[byte_off], bytes[byte_off + 1]]);
                    memory.read_u16(fn64_runtime::RdramAddr::from_offset(addr)) != expected
                }
                4 => {
                    let expected = u32::from_be_bytes([
                        bytes[byte_off],
                        bytes[byte_off + 1],
                        bytes[byte_off + 2],
                        bytes[byte_off + 3],
                    ]);
                    memory.read_u32(fn64_runtime::RdramAddr::from_offset(addr)) != expected
                }
                _ => (0..bpp).any(|i| {
                    memory.read_u8(fn64_runtime::RdramAddr::from_offset(addr + i))
                        != bytes[byte_off + i as usize]
                }),
            };
            if differs {
                dirty_pixels += 1;
                if dirty_pixels > max_dirty {
                    return FramebufferMatch::Changed {
                        dirty_pixels,
                        sampled_pixels,
                    };
                }
                let words = dirty_words.get_or_insert_with(|| vec![0u32; total_pixels.div_ceil(32)]);
                let idx = row_pixel_base + col as usize;
                words[idx >> 5] |= 1u32 << (idx & 31);
            }
        }
    }
    match dirty_words {
        None => FramebufferMatch::Exact,
        Some(words) => FramebufferMatch::PartialCpuOverlay {
            dirty_words: Arc::new(words),
        },
    }
}

fn uniform_seed_bytes_for_rgba(key: ColorTargetKey, rgba: [u8; 4]) -> Vec<u8> {
    let pixels = key.extent().pixels() as usize;
    match key.format() {
        crate::ColorTargetFormat::Index8 => vec![rgba[0]; pixels],
        crate::ColorTargetFormat::Rgba16 => {
            let r = u16::from(rgba[0] >> 3);
            let g = u16::from(rgba[1] >> 3);
            let b = u16::from(rgba[2] >> 3);
            let a = u16::from(rgba[3] >= 128);
            let packed = ((r << 11) | (g << 6) | (b << 1) | a).to_be_bytes();
            let mut out = Vec::with_capacity(pixels * 2);
            for _ in 0..pixels {
                out.extend_from_slice(&packed);
            }
            out
        }
        crate::ColorTargetFormat::Rgba32 => {
            let mut out = Vec::with_capacity(pixels * 4);
            for _ in 0..pixels {
                out.extend_from_slice(&rgba);
            }
            out
        }
    }
}

fn published_geometry_from_hle_pass(
    pass: &crate::hle::provenance::CommittedHlePass,
    scale: PresentationGeometryScale,
    mode: PresentationComposeMode,
) -> PublishedGeometry {
    use crate::hle::provenance::HleReplayOp;
    let key = pass.target_key;
    let seed = match pass.replay_pass.clear_rgba {
        Some(rgba) => Arc::new(uniform_seed_bytes_for_rgba(key, rgba)),
        None => Arc::clone(&pass.committed_target_bytes),
    };
    let mut ops: Vec<Op> = Vec::with_capacity(pass.replay_pass.ops.len());
    let mut pending_tris: Vec<RetrievedTriangleDraw> = Vec::new();
    let mut pending_tmem: Vec<TmemGpuProjection> = Vec::new();
    let mut pending_tiles: Vec<Option<Arc<DrawTiles>>> = Vec::new();
    let mut pending_hp: Vec<Option<[crate::targets::RasterVertex; 3]>> = Vec::new();

    let flush_draws = |ops: &mut Vec<Op>,
                       tris: &mut Vec<RetrievedTriangleDraw>,
                       tmems: &mut Vec<TmemGpuProjection>,
                       tiles: &mut Vec<Option<Arc<DrawTiles>>>,
                       hp: &mut Vec<Option<[crate::targets::RasterVertex; 3]>>| {
        if tris.is_empty() {
            return;
        }
        let count = tris.len();
        let inputs = Arc::new(DrawInputs::new(
            std::mem::take(tris),
            tmems,
            std::mem::take(tiles),
            vec![None; count],
            std::mem::take(hp),
        ));
        tmems.clear();
        ops.push(Op::Draws {
            inputs,
            first: 0,
            count,
            depth_only: false,
        });
    };

    for op in &pass.replay_pass.ops {
        match op {
            HleReplayOp::ColorFill {
                rect,
                rgba,
                is_full_clear,
                ..
            } => {
                if *is_full_clear && pass.replay_pass.clear_rgba == Some(*rgba) {
                    // Already represented by the uniform clear seed.
                    continue;
                }
                flush_draws(
                    &mut ops,
                    &mut pending_tris,
                    &mut pending_tmem,
                    &mut pending_tiles,
                    &mut pending_hp,
                );
                ops.push(Op::Fill {
                    rect: replay::Rect {
                        x0: rect.x0,
                        y0: rect.y0,
                        x1: rect.x1,
                        y1: rect.y1,
                    },
                    rgba: *rgba,
                });
            }
            HleReplayOp::DepthFill {
                rect, depth_norm, ..
            } => {
                flush_draws(
                    &mut ops,
                    &mut pending_tris,
                    &mut pending_tmem,
                    &mut pending_tiles,
                    &mut pending_hp,
                );
                ops.push(Op::DepthFill {
                    rect: replay::Rect {
                        x0: rect.x0,
                        y0: rect.y0,
                        x1: rect.x1,
                        y1: rect.y1,
                    },
                    depth: *depth_norm,
                });
            }
            HleReplayOp::Draw3dTriangle {
                retrieved,
                tmem,
                tiles,
                high_precision_vertices,
                ..
            }
            | HleReplayOp::DrawNon3d {
                retrieved,
                tmem,
                tiles,
                high_precision_vertices,
                ..
            } => {
                pending_tris.push(*retrieved);
                pending_tmem.push(**tmem);
                pending_tiles.push(tiles.map(|t| {
                    Arc::new(DrawTiles {
                        table: t.table,
                        base: t.base,
                        max_level: t.max_level,
                    })
                }));
                pending_hp.push(*high_precision_vertices);
            }
        }
    }
    flush_draws(
        &mut ops,
        &mut pending_tris,
        &mut pending_tmem,
        &mut pending_tiles,
        &mut pending_hp,
    );

    PublishedGeometry {
        key,
        generation: pass.write_generation,
        endpoint_key: worker::MotionEndpointKey::Hle(pass.write_generation),
        scale,
        mode,
        seed,
        cleared_by_rdp: false,
        lineage: Arc::new(replay::Lineage),
        draws: Arc::new(ops),
        widescreen: None,
    }
}

/// Convert VR4300 guest retrace cycles (93.75 MHz) into nanoseconds without
/// `u64` saturation on realistic cycle counts:
/// `cycles * 1_000_000_000 / 93_750_000 == (cycles as u128 * 32) / 3`.
pub(crate) fn guest_cycles_to_ns(cycles: u64) -> u64 {
    let ns = (u128::from(cycles) * 32) / 3;
    u64::try_from(ns).unwrap_or(u64::MAX)
}

impl CommittedGeometry {
    /// Resolve a committed HLE pass against the actually scanned VI target,
    /// sharing `detail::check_support` and physical-byte checks before any
    /// raw-bank-only early rejection (§2.1 #5).
    ///
    /// When provenance capture is disabled, clears any stale provenance store
    /// and returns `None` immediately with zero per-field work.
    fn resolve_hle_for_field(
        &mut self,
        field: &fn64_render::PresentedPostViField,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
        retrace_ordinal: crate::interpolation::scene::RetraceOrdinal,
        scale_factor: u32,
        mode: PresentationComposeMode,
    ) -> Option<Result<(crate::hle::provenance::CommittedHlePass, Option<Arc<Vec<u32>>>), PresentationFallbackDiagnostic>>
    {
        self.sync_capture_generation();
        if !self.control.hle_capture_needed() {
            return None;
        }
        let vi = field.presentation();
        let regs = vi.scanout.registers()?;
        if vi.blanked {
            return None;
        }
        let pass = self
            .hle_provenance
            .committed_pass_for_origin(regs.origin(), |key| {
                detail::row_step(regs, key.extent().width()).is_some()
            })?
            .clone();

        let mapping = match detail::check_support(field, pass.target_key, scale_factor, mode) {
            Ok(mapping) => mapping,
            Err(rejection) => {
                return Some(Err(PresentationFallbackDiagnostic::from_scanout(rejection)));
            }
        };
        let rows = mapping.source_rows();
        let cols = detail::source_cols(field, pass.target_key);
        let cpu_overlay_dirty = match classify_physical_framebuffer_match(
            pass.target_key,
            rows,
            cols,
            &pass.committed_target_bytes,
            memory,
        ) {
            FramebufferMatch::Exact => None,
            FramebufferMatch::PartialCpuOverlay { dirty_words } => Some(dirty_words),
            FramebufferMatch::Changed {
                dirty_pixels,
                sampled_pixels,
            } => {
                return Some(Err(
                    PresentationFallbackDiagnostic::GuestFramebufferOverwritten {
                        dirty_pixels,
                        sampled_pixels,
                    },
                ));
            }
        };

        let resample = regs.resample();
        let (field_parity, is_interlaced_serrated) = match resample.field {
            fn64_render::ViScanoutField::Progressive => (None, false),
            fn64_render::ViScanoutField::InterlacedEven => {
                (Some(crate::interpolation::scene::FieldParity::Even), true)
            }
            fn64_render::ViScanoutField::InterlacedOdd => {
                (Some(crate::interpolation::scene::FieldParity::Odd), true)
            }
        };
        let vi_standard = crate::vi_scanout::vi_standard_from_registers(regs);
        let emulated_timestamp_ns = guest_cycles_to_ns(vi.noise_seed);
        let _sample = self.hle_provenance.freeze_vi_sample(
            &pass,
            retrace_ordinal,
            emulated_timestamp_ns,
            crate::interpolation::ViSwapCount::new(pass.write_generation),
            vi_standard,
            field_parity,
            is_interlaced_serrated,
            cpu_overlay_dirty.is_some(),
        );
        self.control
            .0
            .publish_motion_samples(self.hle_provenance.retained_samples());
        Some(Ok((pass, cpu_overlay_dirty)))
    }

    fn prepare_field(
        &mut self,
        field: &fn64_render::PresentedPostViField,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
        retrace_ordinal: crate::interpolation::scene::RetraceOrdinal,
    ) -> Result<worker::Job, PresentationFallbackDiagnostic> {
        let (stamp, scale) = self
            .sync()
            .ok_or(PresentationFallbackDiagnostic::NotRequested)?;
        let vi = field.presentation();
        let regs = vi
            .scanout
            .registers()
            .ok_or(PresentationFallbackDiagnostic::ScanoutMissingRegisters)?;
        if vi.blanked || field.width() == 0 || field.height() == 0 {
            return Err(PresentationFallbackDiagnostic::ScanoutBlanked);
        }
        let mode = stamp_mode(stamp);
        let widescreen_mode = stamp_widescreen(stamp);

        // True Widescreen 3D (`16:9 Wide` / `21:9 Ultra`): serve a committed
        // HLE perspective 3D pass widened cleanly onto the expanded host canvas.
        // Pure 2D / orthographic scenes (zero perspective draws) and LLE /
        // raw-RDP-only scenes have no entry here and fall through gracefully to
        // pillarboxed 4:3 with zero stretching or glitches.
        if widescreen_mode.is_widened() {
            if let Some(ws_pass) = self
                .hle_widescreen
                .committed_pass_for_origin(regs.origin(), |key| {
                    detail::row_step(regs, key.extent().width()).is_some()
                })
                .cloned()
            {
                let layout = crate::hle::widescreen::WidescreenCanvasLayout::new(
                    widescreen_mode,
                    ws_pass.target_key.extent().width(),
                    ws_pass.target_key.extent().height(),
                );
                let factor = scale.factor();
                let wide_pixels = u64::from(layout.wide_width)
                    .saturating_mul(u64::from(factor))
                    .saturating_mul(u64::from(layout.guest_height))
                    .saturating_mul(u64::from(factor));
                if wide_pixels <= MAX_RASTER_PIXELS {
                    if let Ok(mapping) = detail::check_support(
                        field,
                        ws_pass.target_key,
                        factor,
                        PresentationComposeMode::Direct,
                    ) {
                        let rows = mapping.source_rows();
                        let cols = detail::source_cols(field, ws_pass.target_key);
                        let cpu_overlay_dirty = match classify_physical_framebuffer_match(
                            ws_pass.target_key,
                            rows,
                            cols,
                            &ws_pass.committed_target_bytes,
                            memory,
                        ) {
                            FramebufferMatch::Exact => Some(None),
                            FramebufferMatch::PartialCpuOverlay { dirty_words } => {
                                Some(Some(dirty_words))
                            }
                            FramebufferMatch::Changed { .. } => None,
                        };
                        if let Some(cpu_overlay_dirty) = cpu_overlay_dirty {
                            let seed = match ws_pass.replay_pass.clear_rgba {
                                Some(rgba) => Arc::new(uniform_seed_bytes_for_rgba(
                                    ws_pass.target_key,
                                    rgba,
                                )),
                                None => Arc::clone(&ws_pass.committed_target_bytes),
                            };
                            let geometry = PublishedGeometry {
                                key: ws_pass.target_key,
                                generation: ws_pass.write_generation,
                                endpoint_key: worker::MotionEndpointKey::Hle(
                                    ws_pass.write_generation,
                                ),
                                scale,
                                mode: PresentationComposeMode::Direct,
                                seed,
                                cleared_by_rdp: false,
                                lineage: Arc::new(replay::Lineage),
                                draws: Arc::new(Vec::new()),
                                widescreen: Some(WidescreenJobPayload {
                                    aspect: widescreen_mode,
                                    pass: Arc::clone(&ws_pass.replay_pass),
                                }),
                            };
                            let epoch = self.control().0.epoch();
                            if epoch.scale != stamp {
                                return Err(PresentationFallbackDiagnostic::SettingChanged);
                            }
                            return Ok(worker::Job {
                                epoch,
                                native: field.share_native_field(),
                                geometry,
                                cpu_overlay_dirty,
                            });
                        }
                    }
                }
            }
        }

        // Resolve committed HLE provenance BEFORE raw-bank-only early rejection
        // so HLE targets associate their VI samples sharing the exact same
        // mapping & physical-byte checks. Only serve HLE-derived ordinary HD
        // geometry when `pass.is_complete_for_ordinary_hd()` proves 100% of
        // committed ops were captured without cap latching or hazards; any
        // incomplete/hazardous pass falls through to the canonical non-HLE
        // retained bank path (or native VI pixels) so ordinary HD NEVER drops
        // content!
        let mut saw_incomplete_hle_pass = false;
        if let Some(hle_result) =
            self.resolve_hle_for_field(field, memory, retrace_ordinal, scale.factor(), mode)
        {
            let (pass, cpu_overlay_dirty) = hle_result?;
            if pass.is_complete_for_ordinary_hd() {
                extents(pass.target_key, scale)
                    .ok_or(PresentationFallbackDiagnostic::ScanoutExtentTooLarge)?;
                let geometry = published_geometry_from_hle_pass(&pass, scale, mode);
                if geometry.draws.is_empty() {
                    return Err(PresentationFallbackDiagnostic::HistoryEmpty);
                }
                let epoch = self.control().0.epoch();
                if epoch.scale != stamp {
                    return Err(PresentationFallbackDiagnostic::SettingChanged);
                }
                return Ok(worker::Job {
                    epoch,
                    native: field.share_native_field(),
                    geometry,
                    cpu_overlay_dirty,
                });
            }
            saw_incomplete_hle_pass = true;
        }

        let banks = self.histories.banks_mut();
        trace::record_scanout(field, regs, banks, scale, mode);
        let bank = banks
            .iter_mut()
            .filter(|bank| {
                bank.key.address().get() <= regs.origin()
                    && regs.origin() < bank.key.range().end()
                    && detail::row_step(regs, bank.key.extent().width()).is_some()
            })
            // Declared extents can overlap; the nearest base owns the origin.
            // When two banks share a base (e.g. a shorter stale target and a
            // full-height target), prefer one whose scanout mapping succeeds
            // and covers more rows.
            .max_by_key(|bank| {
                (
                    bank.key.address().get(),
                    detail::check_support(field, bank.key, scale.factor(), mode).is_ok(),
                    bank.key.extent().height(),
                )
            })
            .ok_or(if saw_incomplete_hle_pass {
                PresentationFallbackDiagnostic::HistoryUnsupportedDraw
            } else {
                self.last_diagnostic
            })?;
        bank.presented = true;
        let geometry = bank.snapshot(scale, mode);
        trace::record_target(vi.noise_seed, bank.key, geometry.draws.len());
        extents(bank.key, scale).ok_or(PresentationFallbackDiagnostic::ScanoutExtentTooLarge)?;
        let mapping = detail::check_support(field, bank.key, scale.factor(), mode)
            .map_err(PresentationFallbackDiagnostic::from_scanout)?;
        // Nothing the RDP drew is on screen: guest pixels are the image.
        if geometry.draws.is_empty() && !geometry.cleared_by_rdp {
            return Err(PresentationFallbackDiagnostic::HistoryEmpty);
        }
        let resident = self
            .histories
            .published(geometry.key)
            .ok_or(PresentationFallbackDiagnostic::AwaitingPublishedTarget)?;
        let rows = mapping.source_rows();
        let cols = detail::source_cols(field, geometry.key);
        let cpu_overlay_dirty = match classify_physical_framebuffer_match(
            geometry.key,
            rows,
            cols,
            &resident.bytes,
            memory,
        ) {
            FramebufferMatch::Exact => None,
            FramebufferMatch::PartialCpuOverlay { dirty_words } => Some(dirty_words),
            FramebufferMatch::Changed {
                dirty_pixels,
                sampled_pixels,
            } => {
                return Err(PresentationFallbackDiagnostic::GuestFramebufferOverwritten {
                    dirty_pixels,
                    sampled_pixels,
                });
            }
        };
        // Settings can change on the host while the retrace verifies guest bytes.
        let epoch = self.control().0.epoch();
        if epoch.scale != stamp {
            return Err(PresentationFallbackDiagnostic::SettingChanged);
        }
        Ok(worker::Job {
            epoch,
            native: field.share_native_field(),
            geometry,
            cpu_overlay_dirty,
        })
    }

    /// Offer one post-VI field; `None` when no scale is requested.
    pub(super) fn offer_field(
        &mut self,
        field: &fn64_render::PresentedPostViField,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
    ) -> Option<Refusal> {
        // Advance the true monotonic VI retrace ordinal on EVERY VI field
        // (including blanked, skipped, and unassociated fields) so Guard Policy
        // genuinely detects skipped fields and long intervals.
        let retrace_ordinal = self.advance_vi_retrace();
        if self.sync().is_none() {
            // Even when upscaling is off, if opt-in HLE provenance capture is
            // active, associate and freeze the VI view sample using the exact
            // same memory view and physical-byte verification.
            let _ = self.resolve_hle_for_field(
                field,
                memory,
                retrace_ordinal,
                2,
                PresentationComposeMode::Direct,
            );
            return None;
        }
        Some(self.offer_synced_field(field, memory, retrace_ordinal))
    }

    fn offer_synced_field(
        &mut self,
        field: &fn64_render::PresentedPostViField,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
        retrace_ordinal: crate::interpolation::scene::RetraceOrdinal,
    ) -> Refusal {
        let control = self.control();
        let job = match self.prepare_field(field, memory, retrace_ordinal) {
            Ok(job) => job,
            Err(diagnostic) => {
                let reason = diagnostic.refusal();
                control.0.record_fallback(diagnostic);
                trace::record(
                    trace::Kind::OfferRefused,
                    field.presentation().noise_seed,
                    reason as u64,
                    trace::NONE,
                );
                // Only invalidate already-queued results on true scene/format
                // incompatibility — never discard a valid completed frame due
                // to a transient blank or setting race.
                let invalidates_scene = !matches!(
                    diagnostic,
                    PresentationFallbackDiagnostic::ScanoutBlanked
                ) && matches!(
                    reason,
                    Refusal::GuestFramebufferChanged
                        | Refusal::UnsupportedTask
                        | Refusal::UnsupportedScanout
                );
                if self.previous_eligible && invalidates_scene {
                    let epoch = control.0.invalidate_scene();
                    self.hle_provenance.sync_epoch(epoch);
                    self.previous_eligible = false;
                }
                return reason;
            }
        };
        self.previous_eligible = true;
        if let Err(reason) = control.0.submit(job) {
            return reason;
        }
        let shared = Arc::clone(&control.0);
        if let Err(reason) = control.0.ensure_worker_started(move || {
            (
                Box::new(worker_renderer(shared)),
                Box::new(gpu_compose::Submission::retire),
            )
        }) {
            control
                .0
                .record_fallback(PresentationFallbackDiagnostic::WorkerUnavailable);
            control.0.close();
            return reason;
        }
        Refusal::Pending
    }
}

impl Drop for LiveGeometry {
    fn drop(&mut self) {
        self.control.0.close()
    }
}

fn open_worker_pipeline(
    shared: &worker::Shared,
) -> Result<Box<crate::TrianglePipelineRenderer>, Refusal> {
    let device = {
        let mut slot = shared
            .shared_device
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.opened = true;
        slot.offered.take()
    };
    if let Some(SharedDevice {
        device,
        queue,
        adapter_info,
        downlevel,
        device_token,
    }) = device
    {
        let opened = match downlevel {
            Some(caps) => crate::TrianglePipelineRenderer::from_shared_device_with_downlevel_and_token(
                device,
                queue,
                adapter_info,
                caps,
                device_token,
            ),
            None => crate::TrianglePipelineRenderer::from_shared_device_with_token(
                device,
                queue,
                adapter_info,
                device_token,
            ),
        };
        return opened.map_err(|error| {
            eprintln!(
                "[fn64-render-wgpu] presentation geometry on the shared device failed: {error}"
            );
            Refusal::GpuRenderFailed
        });
    }
    let request = crate::UninitializedTrianglePipeline::new(crate::HeadlessBackend::default());
    match pollster::block_on(request.request()) {
        Ok(crate::TrianglePipelineDeviceOutcome::Ready(pipeline)) => Ok(pipeline),
        _ => Err(Refusal::GpuRenderFailed),
    }
}

// RGBA8 + Depth32Float, one single-sample pair and optionally four
// unresolved samples. Include the active bank in both limits. Three banks keep
// triple-buffered 240p/320p titles resident while `MAX_ATTACHMENT_BYTES` still
// bounds total VRAM for hi-res targets.
const MAX_REPLAY_BANKS: usize = 3;
const MAX_ATTACHMENT_BYTES: u64 = 384 * 1024 * 1024;
const _: () = assert!(MAX_RASTER_PIXELS * 40 <= MAX_ATTACHMENT_BYTES);

fn attachment_bytes(extent: TriangleTargetExtent, msaa: PresentationMsaa) -> u64 {
    let samples = if msaa == PresentationMsaa::X4 { 5 } else { 1 };
    u64::from(extent.width) * u64::from(extent.height) * 8 * samples
}

struct RasterPrefix {
    generation: u64,
    lineage: Arc<replay::Lineage>,
    seed: Arc<Vec<u8>>,
    ops: usize,
}

impl RasterPrefix {
    fn new(geometry: &PublishedGeometry) -> Self {
        Self {
            generation: geometry.generation,
            lineage: Arc::clone(&geometry.lineage),
            seed: Arc::clone(&geometry.seed),
            ops: geometry.draws.len(),
        }
    }

    fn matches(&self, geometry: &PublishedGeometry) -> bool {
        // Generation gaps between worker jobs are normal. Publication
        // replaces the lineage on any gap in the actual target writes.
        self.generation <= geometry.generation
            && self.ops <= geometry.draws.len()
            && Arc::ptr_eq(&self.lineage, &geometry.lineage)
            && Arc::ptr_eq(&self.seed, &geometry.seed)
    }
}

struct CachedRaster<S = crate::targets::ReplaySpan> {
    epoch: worker::Epoch,
    key: ColorTargetKey,
    bytes: u64,
    prefix: Option<RasterPrefix>,
    span: S,
}

struct RasterCache<S = crate::targets::ReplaySpan>(Vec<CachedRaster<S>>);

impl<S> Default for RasterCache<S> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<S> RasterCache<S> {
    fn fits(banks: usize, allocated: u64, incoming: u64) -> bool {
        banks < MAX_REPLAY_BANKS
            && allocated
                .checked_add(incoming)
                .is_some_and(|total| total <= MAX_ATTACHMENT_BYTES)
    }

    fn allocated_bytes(&self) -> u64 {
        self.0
            .iter()
            .map(|bank| bank.bytes)
            .fold(0u64, u64::saturating_add)
    }

    fn store(&mut self, bank: CachedRaster<S>) {
        debug_assert!(Self::fits(
            self.0.len(),
            self.allocated_bytes(),
            bank.bytes
        ));
        self.0.push(bank);
    }

    fn take(
        &mut self,
        epoch: worker::Epoch,
        key: ColorTargetKey,
        bytes: u64,
        scratch_bytes: u64,
    ) -> Option<CachedRaster<S>> {
        self.0.retain(|bank| bank.epoch == epoch);
        // Remove any matching bank before checking the byte cap so its old
        // footprint is not double-counted while a same-key bank that grew
        // (e.g. 4:3 -> 16:9 widescreen) still evicts older banks to stay
        // strictly within `MAX_ATTACHMENT_BYTES`.
        let matched = self
            .0
            .iter()
            .position(|bank| bank.key == key)
            .map(|index| self.0.remove(index));
        while !self.0.is_empty()
            && !Self::fits(
                self.0.len(),
                self.allocated_bytes().saturating_add(scratch_bytes),
                bytes,
            )
        {
            self.0.remove(0);
        }
        matched.filter(|bank| bank.bytes == bytes)
    }
}

fn worker_renderer(
    shared: Arc<worker::Shared>,
) -> impl FnMut(worker::WorkerTask) -> (worker::WorkerOutput, Option<gpu_compose::Submission>) {
    let mut pipe: Option<Result<Box<crate::TrianglePipelineRenderer>, Refusal>> = None;
    let mut composer: Option<gpu_compose::GpuComposer> = None;
    let mut cache: RasterCache = RasterCache::default();
    let mut motion_renderer = motion::MotionScratchRenderer::default();
    // Newest 3 unmodified ordinary 2x Direct GPU endpoints retained on the
    // worker for the active scene epoch while motion capture is enabled.
    let mut motion_endpoints: std::collections::VecDeque<(
        worker::Epoch,
        worker::MotionEndpointKey,
        Arc<GpuComposedImage>,
    )> = std::collections::VecDeque::with_capacity(4);
    move |task| match task {
        worker::WorkerTask::Motion(mjob) => {
            let slot_key = mjob.slot_key;
            let mut submission = None;
            motion_endpoints.retain(|(ep, _, _)| *ep == mjob.epoch);
            let result = (|| -> Result<Arc<GpuComposedImage>, motion::MotionRenderRefusal> {
                if stamp_widescreen(mjob.epoch.scale).is_widened() {
                    return Err(motion::MotionRenderRefusal::UnsupportedScaleOrMode);
                }
                let pipeline = pipe
                    .get_or_insert_with(|| open_worker_pipeline(&shared))
                    .as_mut()
                    .map_err(|err| {
                        motion::MotionRenderRefusal::GpuRenderFailed(format!("{err:?}"))
                    })?;
                let composer = composer.get_or_insert_with(|| {
                    gpu_compose::GpuComposer::new_with_token(
                        pipeline.device(),
                        pipeline.device_token(),
                        pipeline.queue(),
                        pipeline.poll_timeout(),
                    )
                });
                let visible = shared
                    .vi_edge_blanking
                    .load(Ordering::Acquire)
                    .then(|| mjob.native.presentation().scanout.registers())
                    .flatten()
                    .map_or(0..mjob.native.width(), crate::vi_scanout::visible_columns);
                let (prev_endpoint, curr_endpoint) = match &mjob.endpoints {
                    worker::MotionEndpoints::Resident { prev, curr } => {
                        (Arc::clone(prev), Arc::clone(curr))
                    }
                    worker::MotionEndpoints::WorkerCached { prev_key, curr_key } => {
                        let prev = motion_endpoints
                            .iter()
                            .find(|(ep, key, _)| *ep == mjob.epoch && *key == *prev_key)
                            .map(|(_, _, img)| Arc::clone(img))
                            .ok_or(motion::MotionRenderRefusal::EndpointUnavailable)?;
                        let curr = motion_endpoints
                            .iter()
                            .find(|(ep, key, _)| *ep == mjob.epoch && *key == *curr_key)
                            .map(|(_, _, img)| Arc::clone(img))
                            .ok_or(motion::MotionRenderRefusal::EndpointUnavailable)?;
                        (prev, curr)
                    }
                    #[cfg(test)]
                    worker::MotionEndpoints::SyntheticForWorkerScheduling => {
                        return Err(motion::MotionRenderRefusal::EndpointUnavailable);
                    }
                };
                let retained_bytes = cache.allocated_bytes();
                let fidelity = stamp_fidelity(mjob.epoch.scale);
                let raster_started = trace::armed().then(std::time::Instant::now);
                match motion_renderer.render_motion_slot(
                    pipeline,
                    composer,
                    &mjob.pair,
                    &mjob.prev_sample,
                    &mjob.curr_sample,
                    &prev_endpoint,
                    &curr_endpoint,
                    &mjob.native,
                    mjob.alpha,
                    mjob.slot_key.overlay_rev,
                    mjob.scale,
                    mjob.msaa,
                    visible,
                    Some(&shared.texture_pack),
                    fidelity,
                    retained_bytes,
                    mjob.force_full_reconstruct,
                    false,
                ) {
                    Ok(outcome) => {
                        if let Some(started) = raster_started {
                            trace::record(
                                trace::Kind::MotionRaster,
                                slot_key.deadline_index,
                                started.elapsed().as_nanos() as u64,
                                u64::from(outcome.hud_mask_applied),
                            );
                        }
                        submission = outcome.submission;
                        Ok(outcome.image)
                    }
                    Err(err) => {
                        // Always propagate any submitted 3D/HUD GPU work token
                        // so `worker::run_tasks` retires it before the next job.
                        submission = err.pending_submission;
                        Err(err.refusal)
                    }
                }
            })();
            (worker::WorkerOutput::Motion { slot_key, result }, submission)
        }
        worker::WorkerTask::Ordinary(job) => {
        let worker::Job {
            epoch,
            mut native,
            geometry,
            cpu_overlay_dirty,
        } = job;
        let mut submission = None;
        let image = (|| {
            let pipeline = pipe
                .get_or_insert_with(|| open_worker_pipeline(&shared))
                .as_mut()
                .map_err(|err| *err)?;
            let scale = geometry.scale.factor();
            let ws_layout = geometry.widescreen.as_ref().map(|ws| {
                crate::hle::widescreen::WidescreenCanvasLayout::new(
                    ws.aspect,
                    geometry.key.extent().width(),
                    geometry.key.extent().height(),
                )
            });
            let (guest, extent) = match ws_layout {
                Some(layout) => {
                    let guest = layout.wide_extent();
                    let width = guest
                        .width
                        .checked_mul(scale)
                        .ok_or(Refusal::UnsupportedScanout)?;
                    let height = guest
                        .height
                        .checked_mul(scale)
                        .ok_or(Refusal::UnsupportedScanout)?;
                    if u64::from(width) * u64::from(height) > MAX_RASTER_PIXELS {
                        return Err(Refusal::UnsupportedScanout);
                    }
                    (guest, TriangleTargetExtent { width, height })
                }
                None => extents(geometry.key, geometry.scale).ok_or(Refusal::UnsupportedScanout)?,
            };
            if pipeline.geometry_span_key().is_some()
                || !pipeline.supports_geometry_replay_extent(extent)
            {
                shared.record_fallback(PresentationFallbackDiagnostic::GpuRenderFailed);
                return Err(Refusal::GpuRenderFailed);
            }
            let tables = match &geometry.widescreen {
                Some(ws) => detail::tables_widescreen(&native, geometry.key, scale, ws.aspect)?,
                None => detail::tables(&native, geometry.key, scale, geometry.mode)?,
            };
            let visible = shared
                .vi_edge_blanking
                .load(Ordering::Acquire)
                .then(|| native.presentation().scanout.registers())
                .flatten()
                .map_or(0..native.width(), crate::vi_scanout::visible_columns);
            if (tables.geometry_width, tables.geometry_height) != (extent.width, extent.height) {
                return Err(Refusal::UnsupportedScanout);
            }
            let composer = composer.get_or_insert_with(|| {
                gpu_compose::GpuComposer::new_with_token(
                    pipeline.device(),
                    pipeline.device_token(),
                    pipeline.queue(),
                    pipeline.poll_timeout(),
                )
            });
            let native_overlay_mask = cpu_overlay_dirty.as_deref().map(|dirty| {
                detail::build_native_overlay_mask(
                    &tables,
                    scale,
                    geometry.key.extent().width(),
                    dirty,
                )
            });
            let resident_native = native
                .resident_image()
                .and_then(|img| img.as_any().downcast_ref::<GpuComposedImage>())
                .filter(|img| {
                    img.device_token() == pipeline.device_token()
                        && img.device() == pipeline.device()
                        && img.texture().usage().contains(wgpu::TextureUsages::COPY_SRC)
                        && (tables.native_width * 4)
                            .is_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                        && (img.texture().width(), img.texture().height())
                            == (tables.native_width, tables.native_height)
                });
            let native_input = match resident_native {
                Some(img) => gpu_compose::NativeComposeInput::ResidentTexture(img.texture()),
                None => gpu_compose::NativeComposeInput::HostBytes(native.rgba8()),
            };
            let fidelity = stamp_fidelity(epoch.scale);
            let prepared = composer.prepare_visible(
                native_input,
                &tables,
                scale,
                visible,
                native_overlay_mask.as_deref(),
                fidelity.color_32bit,
            );
            let msaa = stamp_msaa(epoch.scale);
            let bytes = attachment_bytes(extent, msaa);
            // If motion scratch attachments plus retained banks would exceed
            // the shared 384 MiB cap, release optional scratch first so
            // ordinary delivery always wins priority.
            let mut scratch_bytes = motion_renderer.budget().snapshot().scratch_attachment_bytes;
            if cache
                .allocated_bytes()
                .saturating_add(bytes)
                .saturating_add(scratch_bytes)
                > MAX_ATTACHMENT_BYTES
            {
                motion_renderer.release_scratch();
                scratch_bytes = 0;
            }
            let cached = cache.take(epoch, geometry.key, bytes, scratch_bytes);
            let allow_reuse = geometry.widescreen.is_none()
                && cpu_overlay_dirty.is_none()
                && !shared.raster_reuse_disabled.load(Ordering::Acquire);
            let prefix_matched = cached
                .as_ref()
                .and_then(|bank| bank.prefix.as_ref())
                .is_some_and(|prefix| allow_reuse && prefix.matches(&geometry));
            let first = if prefix_matched {
                cached
                    .as_ref()
                    .and_then(|bank| bank.prefix.as_ref())
                    .map_or(0, |prefix| prefix.ops)
            } else {
                0
            };
            let mut draws = if let (Some(ws), Some(layout)) = (&geometry.widescreen, ws_layout) {
                #[cfg(all(test, feature = "host-gpu-tests"))]
                shared
                    .replayed_ops
                    .fetch_add(ws.pass.ops.len() as u64, Ordering::Relaxed);
                crate::hle::widescreen::build_widescreen_host_replay(
                    &ws.pass,
                    layout,
                    scale,
                    stamp_sprite_filter(epoch.scale),
                    fidelity,
                    pipeline.max_anisotropy(),
                )
            } else {
                let suffix = &geometry.draws[first..];
                #[cfg(all(test, feature = "host-gpu-tests"))]
                shared
                    .replayed_ops
                    .fetch_add(suffix.len() as u64, Ordering::Relaxed);
                host_draw::collect(
                    suffix,
                    guest,
                    scale,
                    stamp_sprite_filter(epoch.scale),
                    fidelity,
                    pipeline.max_anisotropy(),
                )
            };
            let tick = native.presentation().noise_seed;
            let span = if draws.fixtures.is_empty() && prefix_matched {
                let span = cached.expect("prefix has a resident span").span;
                trace::record(trace::Kind::Raster, tick, 0, 1);
                if pipeline.poisoned().is_some() {
                    return Err(Refusal::GpuRenderFailed);
                }
                submission = Some(composer.submit(span.color(), &prepared));
                span
            } else {
                if draws.fixtures.is_empty() && geometry.cleared_by_rdp && first == 0 {
                    if let Some(rgba) = uniform_seed(&geometry) {
                        host_draw::append_solid_rect(
                            &mut draws,
                            guest,
                            scale,
                            replay::Rect::whole(guest),
                            rgba,
                            None,
                        );
                    } else if geometry.key.format() == crate::ColorTargetFormat::Rgba16
                        && geometry.seed.len() >= 4
                    {
                        let even = u16::from_be_bytes([geometry.seed[0], geometry.seed[1]]);
                        let odd = u16::from_be_bytes([geometry.seed[2], geometry.seed[3]]);
                        host_draw::append_packed_fill(
                            &mut draws,
                            guest,
                            scale,
                            replay::Rect::whole(guest),
                            even,
                            odd,
                        );
                    }
                }
                if draws.fixtures.is_empty() {
                    return Err(Refusal::AwaitingPublishedTarget);
                }
                if let Some(bank) = cached {
                    pipeline.resume_replay(bank.span);
                }
                if first == 0 {
                    pipeline.reset_geometry_span();
                    let expanded;
                    let seed = match (ws_layout, uniform_seed(&geometry)) {
                        (_, Some(rgba)) => crate::targets::GeometrySpanSeed::Uniform(rgba),
                        (Some(layout), None) => {
                            expanded = expand_widescreen_seed(&geometry, layout, scale);
                            crate::targets::GeometrySpanSeed::Pixels(&expanded)
                        }
                        (None, None) => {
                            expanded = expand_seed(&geometry, scale);
                            crate::targets::GeometrySpanSeed::Pixels(&expanded)
                        }
                    };
                    pipeline.begin_geometry_span(geometry.key, extent, seed);
                }
                let raster_started = trace::armed().then(std::time::Instant::now);
                let result = WgpuBackend::submit_presentation_geometry_resident(
                    pipeline,
                    &draws,
                    msaa,
                    Some(&shared.texture_pack),
                    fidelity,
                    |encoder, color| {
                        // Status validation can refuse the image after submission.
                        // Retain its completion independently of that result.
                        submission = Some(composer.encode(encoder, color, &prepared));
                    },
                );
                let span = pipeline.suspend_replay();
                if let Some(started) = raster_started {
                    trace::record(
                        trace::Kind::Raster,
                        tick,
                        started.elapsed().as_nanos() as u64,
                        if first == 0 { 0 } else { 2 },
                    );
                }
                result.map_err(|error| {
                    if trace::armed() {
                        eprintln!("[fn64-geometry-trace] raster refused: {error}");
                    }
                    shared.record_fallback(PresentationFallbackDiagnostic::GpuRenderFailed);
                    Refusal::GpuRenderFailed
                })?;
                span
            };
            cache.store(CachedRaster {
                epoch,
                key: geometry.key,
                bytes,
                span,
                prefix: allow_reuse.then(|| RasterPrefix::new(&geometry)),
            });
            if geometry.widescreen.is_none()
                && shared.motion_capture_enabled.load(Ordering::Acquire)
                && geometry.scale == PresentationGeometryScale::X2
                && geometry.mode == PresentationComposeMode::Direct
            {
                motion_endpoints.retain(|(ep, _, _)| *ep == epoch);
                if let Some(existing) = motion_endpoints
                    .iter_mut()
                    .find(|(_, key, _)| *key == geometry.endpoint_key)
                {
                    existing.2 = Arc::clone(&prepared.output);
                } else {
                    if motion_endpoints.len() >= 3 {
                        motion_endpoints.pop_front();
                    }
                    motion_endpoints.push_back((
                        epoch,
                        geometry.endpoint_key,
                        Arc::clone(&prepared.output),
                    ));
                }
            } else if !motion_endpoints.is_empty() {
                motion_endpoints.clear();
            }
            fn64_render::PresentationGeometry::resident(
                tables.origin,
                scale,
                tables.output_width * scale,
                tables.native_height * scale,
                prepared.output,
            )
            .map_err(|_| Refusal::UnsupportedScanout)
        })();
        native.set_presentation_geometry(image);
        (worker::WorkerOutput::Ordinary(native), submission)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replay_attachment_budget_counts_both_banks_and_unresolved_samples() {
        let extent = TriangleTargetExtent {
            width: 2560,
            height: 1920,
        };
        let single = attachment_bytes(extent, PresentationMsaa::Off);
        let sampled = attachment_bytes(extent, PresentationMsaa::X4);
        assert_eq!(sampled, single * 5);
        assert!(RasterCache::<()>::fits(1, sampled, sampled));
        assert!(RasterCache::<()>::fits(2, 2 * single, single));
        assert!(!RasterCache::<()>::fits(3, 3 * single, single));
        let largest = attachment_bytes(
            TriangleTargetExtent {
                width: 4096,
                height: 2048,
            },
            PresentationMsaa::X4,
        );
        assert!(RasterCache::<()>::fits(0, 0, largest));
        assert!(!RasterCache::<()>::fits(1, sampled, largest));
    }

    #[test]
    fn raster_cache_same_key_growth_evicts_to_stay_within_384_mib_cap() {
        let epoch = worker::Epoch {
            scale: 4,
            scene: 0,
        };
        let key = |addr: u32| {
            ColorTargetKey::try_new(
                fn64_render_ir::PhysicalAddress::try_new(addr).unwrap(),
                crate::ColorTargetExtent::try_new(512, 384).unwrap(),
                crate::ColorTargetFormat::Rgba16,
            )
            .unwrap()
        };
        let k0 = key(0x0010_0000);
        let k1 = key(0x0020_0000);
        let k2 = key(0x0030_0000);
        // 3 banks at 512x384 @ 4x (2048x1536) + 4x MSAA = 3 * 120 MiB = 360 MiB.
        let pillarboxed_bytes = attachment_bytes(
            TriangleTargetExtent {
                width: 512 * 4,
                height: 384 * 4,
            },
            PresentationMsaa::X4,
        );
        let widescreen_bytes = attachment_bytes(
            TriangleTargetExtent {
                width: 682 * 4,
                height: 384 * 4,
            },
            PresentationMsaa::X4,
        );
        assert_eq!(pillarboxed_bytes * 3, 360 * 1024 * 1024);
        assert!(pillarboxed_bytes * 2 + widescreen_bytes > MAX_ATTACHMENT_BYTES);

        let mut cache: RasterCache<()> = RasterCache::default();
        for k in [k0, k1, k2] {
            assert!(cache.take(epoch, k, pillarboxed_bytes, 0).is_none());
            cache.store(CachedRaster {
                epoch,
                key: k,
                bytes: pillarboxed_bytes,
                prefix: None,
                span: (),
            });
        }
        assert_eq!(cache.0.len(), 3);
        assert_eq!(cache.allocated_bytes(), pillarboxed_bytes * 3);

        // Same-size reuse on k0 returns the existing bank and keeps all 3 resident.
        let reused = cache.take(epoch, k0, pillarboxed_bytes, 0);
        assert!(reused.is_some());
        cache.store(reused.unwrap());
        assert_eq!(cache.0.len(), 3);

        // Same-key growth on k0 (512x384 -> 682x384 widescreen) must drop the
        // undersized span, evict older bank(s) so total stays <= 384 MiB, and
        // allow storing the enlarged bank without tripping debug_assert.
        let grown = cache.take(epoch, k0, widescreen_bytes, 0);
        assert!(
            grown.is_none(),
            "resized bank must not reuse an attachment of different byte size"
        );
        cache.store(CachedRaster {
            epoch,
            key: k0,
            bytes: widescreen_bytes,
            prefix: None,
            span: (),
        });
        assert!(
            cache.allocated_bytes() <= MAX_ATTACHMENT_BYTES,
            "allocated {} exceeded cap {}",
            cache.allocated_bytes(),
            MAX_ATTACHMENT_BYTES
        );
        assert_eq!(cache.0.len(), 2);
    }

    #[test]
    fn toggling_back_invalidates_the_previous_field() {
        let state = LiveGeometry::default();
        let a = state.control();
        let b = a.clone();
        a.set_scale(Some(PresentationGeometryScale::X2));
        let first = state.requested().unwrap();
        b.set_scale(Some(PresentationGeometryScale::X2));
        assert_eq!(state.requested(), Some(first));
        a.set_scale(None);
        assert_eq!(state.requested(), None);
        b.set_scale(Some(PresentationGeometryScale::X2));
        assert_ne!(state.requested().unwrap().0, first.0);
    }

    #[test]
    fn compose_mode_sprite_filter_and_scale_share_one_stamp_without_collisions() {
        use PresentationComposeMode::{Direct, NativeMean};
        use PresentationGeometryScale::{X2, X4, X8};
        use PresentationSpriteFilter::{EdgeSmooth, Off, Smart2d, Smooth};
        let state = LiveGeometry::default();
        let control = state.control();
        assert_eq!(control.compose_mode(), Direct);
        assert_eq!(control.sprite_filter(), Off);
        let mut seen = std::collections::HashSet::new();
        for scale in [X2, X4, X8] {
            control.set_scale(Some(scale));
            for mode in [Direct, NativeMean, Direct] {
                control.set_compose_mode(mode);
                for filter in [Off, Smooth, EdgeSmooth, Smart2d, Off, Smart2d] {
                    control.set_sprite_filter(filter);
                    let (stamp, requested) = state.requested().unwrap();
                    assert_eq!(
                        (requested, control.compose_mode(), control.sprite_filter()),
                        (scale, mode, filter)
                    );
                    assert_eq!(stamp_sprite_filter(stamp), filter);
                    assert!(seen.insert(stamp), "stamp {stamp:#x} repeated");
                }
            }
        }
        let before = state.requested().unwrap().0;
        control.set_compose_mode(Direct);
        control.set_scale(Some(X8));
        control.set_sprite_filter(Smart2d);
        assert_eq!(
            state.requested().unwrap().0,
            before,
            "no-op settings keep the stamp"
        );
        control.set_compose_mode(NativeMean);
        control.set_sprite_filter(Smooth);
        control.set_scale(None);
        assert_eq!(state.requested(), None);
        assert_eq!(
            (control.compose_mode(), control.sprite_filter()),
            (NativeMean, Smooth),
            "the mode and filter outlive disabling"
        );
        assert_eq!(control.msaa(), PresentationMsaa::X4);
        assert!(!control.vi_deblur());
        control.set_scale(Some(X2));
        let s0 = state.requested().unwrap().0;
        control.set_msaa(PresentationMsaa::Off);
        let s1 = state.requested().unwrap().0;
        assert_ne!(s0, s1);
        assert_eq!(control.msaa(), PresentationMsaa::Off);
        assert_eq!(stamp_msaa(s1), PresentationMsaa::Off);
        control.set_vi_deblur(true);
        let s2 = state.requested().unwrap().0;
        assert_ne!(s1, s2);
        assert!(control.vi_deblur());
        assert!(stamp_vi_deblur(s2));
        control.set_msaa(PresentationMsaa::X4);
        control.set_vi_deblur(false);
        let s3 = state.requested().unwrap().0;
        assert_ne!(
            s0, s3,
            "toggling MSAA/VI de-blur away and back bumps generation"
        );
        // FrameRateTarget lives on PresentationInterpolationControl and must
        // not gratuitously invalidate cached presentation rasters.
        assert_eq!(control.frame_rate_target(), crate::FrameRateTarget::Native);
        control.set_frame_rate_target(crate::FrameRateTarget::Hz30);
        assert_eq!(control.frame_rate_target(), crate::FrameRateTarget::Hz30);
        assert_eq!(state.requested().unwrap().0, s3);
        control.set_frame_rate_target(crate::FrameRateTarget::Hz60);
        assert_eq!(control.frame_rate_target(), crate::FrameRateTarget::Hz60);
        assert_eq!(state.requested().unwrap().0, s3);
        control.set_frame_rate_target(crate::FrameRateTarget::Hz120);
        assert_eq!(control.frame_rate_target(), crate::FrameRateTarget::Hz120);
        assert_eq!(state.requested().unwrap().0, s3);
        control.set_frame_rate_target(crate::FrameRateTarget::Native);
        assert_eq!(control.frame_rate_target(), crate::FrameRateTarget::Native);
        assert_eq!(state.requested().unwrap().0, s3);

        // True Widescreen 3D mode shares the stamp and bumps generation on every
        // transition so 4:3 -> 16:9 -> 21:9 -> 4:3 never collides with prior stamps.
        use crate::PresentationWidescreenMode::{Classic, Ultra21x9, Wide16x9};
        assert_eq!(control.widescreen_mode(), Classic);
        control.set_widescreen_mode(Wide16x9);
        let ws1 = state.requested().unwrap().0;
        assert_ne!(ws1, s3);
        assert_eq!(control.widescreen_mode(), Wide16x9);
        assert_eq!(stamp_widescreen(ws1), Wide16x9);
        control.set_widescreen_mode(Ultra21x9);
        let ws2 = state.requested().unwrap().0;
        assert_ne!(ws2, ws1);
        assert_eq!(control.widescreen_mode(), Ultra21x9);
        assert_eq!(stamp_widescreen(ws2), Ultra21x9);
        control.set_widescreen_mode(Classic);
        let ws3 = state.requested().unwrap().0;
        assert_ne!(ws3, s3);
        assert_eq!(control.widescreen_mode(), Classic);
        assert_eq!(stamp_widescreen(ws3), Classic);
    }

    #[test]
    fn fidelity_toggles_update_stamp_bump_generation_and_clamp_anisotropy() {
        use PresentationAnisotropy::{Off as AfOff, X16, X4, X8};
        use PresentationGeometryPrecision::{FloatVertex32BitZ, Standard};
        use PresentationGeometryScale::X4 as Scale4x;
        use PresentationTextureFilter::{Authentic, Bilinear, Nearest};

        let state = LiveGeometry::default();
        let control = state.control();

        // Exact defaults preserve baseline.
        assert_eq!(control.anisotropy(), AfOff);
        assert_eq!(control.texture_filter(), Authentic);
        assert!(!control.color_32bit());
        assert_eq!(control.geometry_precision(), Standard);
        assert_eq!(control.fidelity(), PresentationFidelity::default());
        assert!(!control.hle_capture_needed());

        control.set_scale(Some(Scale4x));
        let mut seen = std::collections::HashSet::new();
        let s0 = state.requested().unwrap().0;
        seen.insert(s0);

        for af in [X4, X8, X16, AfOff] {
            control.set_anisotropy(af);
            let s = state.requested().unwrap().0;
            assert_eq!(control.anisotropy(), af);
            assert!(seen.insert(s), "anisotropy stamp {s:#x} repeated");
            // No-op write keeps the stamp unchanged.
            control.set_anisotropy(af);
            assert_eq!(state.requested().unwrap().0, s);
        }

        for tf in [Nearest, Bilinear, Authentic] {
            control.set_texture_filter(tf);
            let s = state.requested().unwrap().0;
            assert_eq!(control.texture_filter(), tf);
            assert!(seen.insert(s), "texture filter stamp {s:#x} repeated");
        }

        for c32 in [true, false] {
            control.set_color_32bit(c32);
            let s = state.requested().unwrap().0;
            assert_eq!(control.color_32bit(), c32);
            assert!(seen.insert(s), "color_32bit stamp {s:#x} repeated");
        }

        // High-precision HLE geometry enables HLE capture only when scale is HD,
        // and bumps motion_capture_generation on every active/inactive transition.
        let gen0 = control.0.motion_capture_generation.load(Ordering::Acquire);
        control.set_geometry_precision(FloatVertex32BitZ);
        assert!(control.hle_capture_needed());
        let gen1 = control.0.motion_capture_generation.load(Ordering::Acquire);
        assert_eq!(gen1, gen0 + 1);
        assert_eq!(control.geometry_precision(), FloatVertex32BitZ);
        assert_eq!(
            control.fidelity(),
            PresentationFidelity {
                anisotropy: AfOff,
                texture_filter: Authentic,
                color_32bit: false,
                geometry_precision: FloatVertex32BitZ,
            }
        );

        // Dropping back to 1x disables HLE capture and bumps capture generation.
        control.set_scale(None);
        assert!(!control.hle_capture_needed());
        assert_eq!(
            control.0.motion_capture_generation.load(Ordering::Acquire),
            gen1 + 1
        );

        // Returning to 4x re-enables HLE capture, then toggling back to Standard disables it.
        control.set_scale(Some(Scale4x));
        assert!(control.hle_capture_needed());
        control.set_geometry_precision(Standard);
        assert!(!control.hle_capture_needed());
        assert_ne!(
            state.requested().unwrap().0,
            s0,
            "toggling away and back always advances generation"
        );

        // Graceful anisotropy clamping against unsupported or lower device limits.
        for max_supported in [0u16, 1, 4, 8, 16] {
            let expected_cap = max_supported.max(1);
            for af in [AfOff, X4, X8, X16] {
                let want = af.clamp_value().min(expected_cap);
                assert_eq!(af.effective_shader_taps(max_supported, Authentic), want);
                assert_eq!(af.effective_shader_taps(max_supported, Bilinear), want);
                assert_eq!(af.effective_shader_taps(max_supported, Nearest), 1);
                assert_eq!(af.effective_sampler_clamp(max_supported, Authentic), want);
                assert_eq!(af.effective_sampler_clamp(max_supported, Bilinear), want);
                // WebGPU forbids anisotropy_clamp > 1 with Nearest filtering.
                assert_eq!(af.effective_sampler_clamp(max_supported, Nearest), 1);
            }
        }
    }

    /// The concurrent presenter and the idle `present` run one committed
    /// scanout: same pixels and the same geometry refusal for one request,
    /// with a scale requested and with none.
    #[test]
    fn concurrent_and_idle_presentation_share_committed_geometry() {
        use fn64_render::{
            ConcurrentViPresentation, PresentRequest, PresentedPostViFieldAvailability,
            RenderBackend,
        };
        let (mut backend, _session) = WgpuBackend::try_new().unwrap();
        backend.enable_presented_post_vi_field_delivery().unwrap();
        let presenter = backend
            .concurrent_vi_presenter()
            .expect("wgpu provides one");
        let control = backend.presentation_geometry_control();
        let (origin, width, height) = (0x2000u32, 8u32, 4u32);
        let mut storage = vec![0u8; 0x80_0000];
        for i in 0..(width * height * 2) as usize {
            storage[(origin as usize + i) ^ 3] = (i as u8).wrapping_mul(29).wrapping_add(3);
        }
        let mut words = [0u32; fn64_render::ViScanoutRegisters::WORD_COUNT];
        words[0] = 2 | (3 << 8);
        words[1] = origin;
        words[2] = width;
        words[9] = width;
        words[10] = height * 2;
        words[12] = u32::from(fn64_render::ViScaleAxis::ONE);
        words[13] = u32::from(fn64_render::ViScaleAxis::ONE);
        let vi = fn64_render::ViPresentation {
            blanked: false,
            fade: None,
            repeat_line: false,
            scanout: fn64_render::ViScanoutState::Registers(
                fn64_render::ViScanoutRegisters::from_words(words),
            ),
            noise_seed: 7,
        };
        let request =
            || PresentRequest::live(vi, fn64_runtime::PhysicalRdramRead::from_storage(&storage));
        for scale in [None, Some(PresentationGeometryScale::X4)] {
            control.set_scale(scale);
            backend.present(request()).unwrap();
            let PresentedPostViFieldAvailability::Ready(idle) =
                backend.take_presented_post_vi_field()
            else {
                panic!("idle present delivers a post-VI field")
            };
            let ConcurrentViPresentation::Presented {
                post_vi: PresentedPostViFieldAvailability::Ready(concurrent),
                ..
            } = presenter.present_concurrent(request()).unwrap()
            else {
                panic!("concurrent present delivers a post-VI field")
            };
            assert_eq!(concurrent.rgba8(), idle.rgba8());
            assert_eq!(concurrent.presentation(), idle.presentation());
            assert_eq!(
                concurrent.presentation_geometry().err(),
                idle.presentation_geometry().err()
            );
            if scale.is_some() {
                assert_eq!(
                    idle.presentation_geometry().err(),
                    Some(Refusal::AwaitingPublishedTarget)
                );
            }
        }
    }

    #[test]
    fn a_mixed_packet_uses_the_packed_pre_draw_clear_at_each_column() {
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x1000).unwrap();
        let key = ColorTargetKey::try_new(
            layout.address(0x100).unwrap(),
            crate::ColorTargetExtent::try_new(3, 2).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let seed = rgba16_clear_seed(key, crate::FillColor::from_wire(0x07c1003e));
        assert_eq!(seed, [0x07, 0xc1, 0x00, 0x3e, 0x07, 0xc1].repeat(2));
    }

    #[test]
    fn only_exact_committed_color_coverage_starts_a_new_bank() {
        use fn64_render_ir::{
            AccessMode, AccessPurpose, OperationId, PhysicalMemoryLayout, RdramResource,
            ResourceAccess,
        };
        let layout = PhysicalMemoryLayout::try_new(0x1000).unwrap();
        let key = ColorTargetKey::try_new(
            layout.address(0x100).unwrap(),
            crate::ColorTargetExtent::try_new(4, 2).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let write = |start, end| {
            let access = ResourceAccess::try_new(
                OperationId::new(0),
                AccessMode::Write,
                AccessPurpose::RenderTarget,
                ResourceRegion::Rdram {
                    resource: RdramResource::ColorFramebuffer,
                    range: layout.range(start, end).unwrap(),
                },
            )
            .unwrap();
            CompletedWrite::try_from_bytes(access, &vec![0; (end - start) as usize]).unwrap()
        };
        assert!(complete_fill(
            key,
            &[write(0x108, 0x110), write(0x100, 0x108)]
        ));
        assert!(!complete_fill(
            key,
            &[write(0x100, 0x106), write(0x108, 0x110)]
        ));
        assert!(!complete_fill(key, &[write(0x102, 0x112)]));
    }
    #[test]
    fn current_vi_memory_must_equal_all_published_target_bytes() {
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x800000).unwrap();
        let key = ColorTargetKey::try_new(
            layout.address(0x100).unwrap(),
            crate::ColorTargetExtent::try_new(2, 2).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let bytes = [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0];
        let mut storage = vec![0; layout.bytes() as usize];
        for (i, &byte) in bytes.iter().enumerate() {
            storage[(0x100 + i) ^ 3] = byte;
        }
        assert!(physical_bytes_match(
            key,
            0..2,
            &bytes,
            &fn64_runtime::PhysicalRdramRead::from_storage(&storage)
        ));
        storage[0x107 ^ 3] ^= 1;
        assert!(!physical_bytes_match(
            key,
            0..2,
            &bytes,
            &fn64_runtime::PhysicalRdramRead::from_storage(&storage)
        ));
    }

    #[test]
    fn partial_cpu_overlay_classifier_admits_bounded_hud_and_rejects_full_overwrite() {
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x800000).unwrap();
        let key = ColorTargetKey::try_new(
            layout.address(0x100).unwrap(),
            crate::ColorTargetExtent::try_new(8, 4).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let bytes = vec![0x33u8; (8 * 4 * 2) as usize];
        let mut storage = vec![0u8; layout.bytes() as usize];
        for (i, &byte) in bytes.iter().enumerate() {
            storage[(0x100 + i) ^ 3] = byte;
        }
        // Unsampled row 3 modified while VI samples rows 0..3 -> still Exact.
        storage[(0x100 + 3 * 16) ^ 3] ^= 0xff;
        assert!(matches!(
            classify_physical_framebuffer_match(
                key,
                (0..3).step_by(1),
                0..8,
                &bytes,
                &fn64_runtime::PhysicalRdramRead::from_storage(&storage)
            ),
            FramebufferMatch::Exact
        ));
        // Unsampled column 7 modified while VI samples cols 0..7 -> still Exact.
        storage[(0x100 + 7 * 2) ^ 3] ^= 0xff;
        assert!(matches!(
            classify_physical_framebuffer_match(
                key,
                (0..3).step_by(1),
                0..7,
                &bytes,
                &fn64_runtime::PhysicalRdramRead::from_storage(&storage)
            ),
            FramebufferMatch::Exact
        ));
        // 2 of 24 sampled pixels modified (~8% <= 25%) -> PartialCpuOverlay with exact bitmask.
        storage[(0x100 + 2) ^ 3] ^= 0xff; // (x=1, y=0)
        storage[(0x100 + 16 + 4) ^ 3] ^= 0xff; // (x=2, y=1) -> idx 10
        match classify_physical_framebuffer_match(
            key,
            (0..3).step_by(1),
            0..7,
            &bytes,
            &fn64_runtime::PhysicalRdramRead::from_storage(&storage),
        ) {
            FramebufferMatch::PartialCpuOverlay { dirty_words } => {
                let dirty_pixels: u32 = dirty_words.iter().map(|w| w.count_ones()).sum();
                assert_eq!(dirty_pixels, 2);
                assert_ne!(dirty_words[0] & (1 << 1), 0);
                assert_ne!(dirty_words[0] & (1 << 10), 0);
                assert_eq!(dirty_words[0] & (1 << 0), 0);
            }
            other => panic!("expected PartialCpuOverlay, got {:?}", std::mem::discriminant(&other)),
        }
        // Overwriting > 25% of sampled pixels fails closed to Changed.
        for col in 0..7 {
            storage[(0x100 + col * 2) ^ 3] ^= 0xaa;
        }
        assert!(matches!(
            classify_physical_framebuffer_match(
                key,
                (0..3).step_by(1),
                0..7,
                &bytes,
                &fn64_runtime::PhysicalRdramRead::from_storage(&storage)
            ),
            FramebufferMatch::Changed { .. }
        ));
    }

    #[test]
    fn fallback_diagnostics_map_to_expected_refusals_and_labels() {
        let diag = PresentationFallbackDiagnostic::GuestFramebufferOverwritten {
            dirty_pixels: 500,
            sampled_pixels: 1000,
        };
        assert_eq!(diag.refusal(), Refusal::GuestFramebufferChanged);
        assert_eq!(diag.refusal().label(), "guest-fb-changed");
        assert!(diag.to_string().contains("500/1000"));
        assert_eq!(
            PresentationFallbackDiagnostic::ScanoutBlanked.refusal(),
            Refusal::UnsupportedScanout
        );
        assert_eq!(
            PresentationFallbackDiagnostic::HistoryUnknownDepth.refusal(),
            Refusal::UnsupportedTask
        );
    }

    #[test]
    fn blanked_zero_extent_field_does_not_invalidate_scene_epoch() {
        let live = LiveGeometry::default();
        let control = live.control();
        control.set_scale(Some(PresentationGeometryScale::X4));
        let mut committed = live.committed();
        let _ = committed.sync();
        committed.previous_eligible = true;

        let epoch_before = control.scene_epoch();
        let storage = vec![0u8; 0x80_0000];
        let memory = fn64_runtime::PhysicalRdramRead::from_storage(&storage);

        let mut zero_regs = [0u32; fn64_render::ViScanoutRegisters::WORD_COUNT];
        zero_regs[0] = 2;
        zero_regs[1] = 0x0010_0000;
        zero_regs[2] = 320;
        let zero_extent = fn64_render::PresentedPostViField::rgba8888(
            fn64_render::ViPresentation {
                noise_seed: 10,
                blanked: false,
                scanout: fn64_render::ViScanoutState::Registers(
                    fn64_render::ViScanoutRegisters::from_words(zero_regs),
                ),
                ..Default::default()
            },
            0,
            0,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            committed.offer_field(&zero_extent, &memory),
            Some(Refusal::UnsupportedScanout)
        );
        assert_eq!(
            control.last_fallback_diagnostic(),
            Some(PresentationFallbackDiagnostic::ScanoutBlanked)
        );
        assert_eq!(
            control.scene_epoch(),
            epoch_before,
            "zero-extent blanked scanout must not invalidate the active scene epoch"
        );
        assert!(committed.previous_eligible);

        let mut regs = [0u32; fn64_render::ViScanoutRegisters::WORD_COUNT];
        regs[0] = 2;
        regs[1] = 0x0010_0000;
        regs[2] = 320;
        regs[9] = 320;
        regs[10] = 480;
        let explicit_blank = fn64_render::PresentedPostViField::rgba8888(
            fn64_render::ViPresentation {
                noise_seed: 11,
                blanked: true,
                scanout: fn64_render::ViScanoutState::Registers(
                    fn64_render::ViScanoutRegisters::from_words(regs),
                ),
                ..Default::default()
            },
            320,
            240,
            vec![0; 320 * 240 * 4],
        )
        .unwrap();
        assert_eq!(
            committed.offer_field(&explicit_blank, &memory),
            Some(Refusal::UnsupportedScanout)
        );
        assert_eq!(control.scene_epoch(), epoch_before);
        assert!(committed.previous_eligible);

        // A genuinely incompatible non-blank task/scanout still invalidates the scene.
        committed.last_diagnostic = PresentationFallbackDiagnostic::HistoryUnsupportedDraw;
        let incompatible = fn64_render::PresentedPostViField::rgba8888(
            fn64_render::ViPresentation {
                noise_seed: 12,
                blanked: false,
                scanout: fn64_render::ViScanoutState::Registers(
                    fn64_render::ViScanoutRegisters::from_words(regs),
                ),
                ..Default::default()
            },
            320,
            240,
            vec![0; 320 * 240 * 4],
        )
        .unwrap();
        assert_eq!(
            committed.offer_field(&incompatible, &memory),
            Some(Refusal::UnsupportedTask)
        );
        assert_ne!(
            control.scene_epoch(),
            epoch_before,
            "non-blank incompatible task must invalidate the scene epoch"
        );
        assert!(!committed.previous_eligible);
    }

    #[test]
    fn same_base_bank_selection_prefers_scanout_supported_full_height_bank() {
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x80_0000).unwrap();
        let base_addr = 0x0010_0000u32;
        let full_key = ColorTargetKey::try_new(
            layout.address(base_addr).unwrap(),
            crate::ColorTargetExtent::try_new(640, 480).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let short_key = ColorTargetKey::try_new(
            layout.address(base_addr).unwrap(),
            crate::ColorTargetExtent::try_new(640, 240).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();

        let live = LiveGeometry::default();
        let control = live.control();
        control.set_scale(Some(PresentationGeometryScale::X4));
        let mut committed = live.committed();
        let (stamp, _) = committed.sync().unwrap();

        let commit_clear = |committed: &mut CommittedGeometry,
                            key: ColorTargetKey,
                            sub_id: u64| {
            let w = key.extent().width();
            let h = key.extent().height();
            let words64 = [
                // SetColorImage RGBA16, width, base_addr
                (0x3fu64 << 56)
                    | (2u64 << 51)
                    | (u64::from(w - 1) << 32)
                    | u64::from(key.address().get()),
                // SetScissor [0..w, 0..h)
                (0x2du64 << 56) | (u64::from(w * 4) << 12) | u64::from(h * 4),
                // SetOtherMode: CycleType::Fill (3 << 52)
                (0x2fu64 << 56) | (3u64 << 52),
                // SetFillColor: black RGBA5551 (0x0001_0001)
                (0x37u64 << 56) | 0x0001_0001u64,
                // FillRectangle [0..w-1, 0..h-1]
                (0x36u64 << 56)
                    | (u64::from((w - 1) * 4) << 44)
                    | (u64::from((h - 1) * 4) << 32),
            ];
            let mut words = Vec::with_capacity(words64.len() * 2);
            for word in words64 {
                words.push((word >> 32) as u32);
                words.push(word as u32);
            }
            let end = 0x4000 + u32::try_from(words.len() * 4).unwrap();
            let sub =
                fn64_render::OwnedRawDpcSubmission::from_rdram_words(0x4000, end, words).unwrap();
            let cap = fn64_render::OwnedRawDpcCapture::new(
                sub.clone(),
                layout,
                sub_id,
                fn64_render_ir::TemporalBoundary::new(
                    sub_id,
                    fn64_render_ir::DpInterruptState::Clear,
                ),
            );
            let seed = crate::production::plan::planning_seed_journal(&sub, layout).unwrap();
            let decoded_ticket =
                crate::production::plan::finalize_capture_with_zero_reads(&cap, seed).unwrap();
            let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
                .unwrap()
                .into_roles();
            let ticket = queue.submit(decoded_ticket).unwrap();
            let submission = ticket.identity();
            let state = crate::RdpState::default();
            let decoded = crate::raw_dpc::decode_raw_dpc_for_planning(ticket, &state).unwrap();
            let plan = MemberPlan::from_decode(&decoded, &state, layout, stamp, |_| h);
            let inputs = Arc::new(DrawInputs::new(
                Vec::new(),
                &[],
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ));
            let mut bytes = Vec::with_capacity((w * h * 2) as usize);
            for _ in 0..(w * h) {
                bytes.extend_from_slice(&0x0001u16.to_be_bytes());
            }
            committed
                .histories
                .commit(
                    &submission,
                    Some((&plan, &inputs)),
                    vec![(key, 1, 1, Arc::new(bytes))],
                )
                .unwrap();
        };

        // Commit full-height 640x480 first, then shorter 640x240 second at the
        // same base address so naive last-wins same-base tie-breaking would
        // select the incompatible 240-row bank.
        commit_clear(&mut committed, full_key, 1);
        commit_clear(&mut committed, short_key, 2);

        let mut storage = vec![0u8; layout.bytes() as usize];
        for px in 0..(640 * 480) {
            let off = base_addr as usize + px * 2;
            storage[off ^ 3] = 0x00;
            storage[(off + 1) ^ 3] = 0x01;
        }
        let memory = fn64_runtime::PhysicalRdramRead::from_storage(&storage);

        // Interlaced doubled-stride 640x480 VI field (vi_width = 1280,
        // source_y = 2, 237 output lines spanning rows 2..476 step 2).
        let mut regs = [0u32; fn64_render::ViScanoutRegisters::WORD_COUNT];
        regs[0] = (1 << 6) | 2; // serrate + RGBA16
        regs[1] = base_addr + 640 * 2 * 2; // row 2
        regs[2] = 1280; // doubled stride
        regs[9] = (108 << 16) | 748; // h_start: 640 pixels
        regs[10] = (37 << 16) | 511; // v_start: 237 lines
        regs[12] = 1024; // x_scale = 1.0
        regs[13] = 1024; // y_scale = 1.0 (step 2 via doubled vi_width)
        let field = fn64_render::PresentedPostViField::rgba8888(
            fn64_render::ViPresentation {
                noise_seed: 20,
                blanked: false,
                scanout: fn64_render::ViScanoutState::Registers(
                    fn64_render::ViScanoutRegisters::from_words(regs),
                ),
                ..Default::default()
            },
            640,
            237,
            vec![0; 640 * 237 * 4],
        )
        .unwrap();

        let job = committed
            .prepare_field(
                &field,
                &memory,
                crate::interpolation::scene::RetraceOrdinal::new(1),
            )
            .expect("must select the scanout-supported 640x480 bank over stale 640x240");
        assert_eq!(job.geometry.key, full_key);
    }

    #[test]
    fn unified_scene_epoch_accepts_valid_motion_job_after_toggle_and_invalidation() {
        use crate::hle::provenance::{HleReplayPass, PendingHlePass};
        use crate::interpolation::matching::{plan_frame_pair, PlannerScratch};
        use crate::interpolation::scene::{
            InterpTelemetryCounters, MotionGuardPolicy, OverlayRevision, RetraceOrdinal, TaskSeq,
        };
        use crate::interpolation::tests::scenes::scene_discriminating_translation_midpoint;
        use crate::interpolation::RationalAlpha;

        let live = LiveGeometry::default();
        let control = live.control();
        let mut committed = live.committed();

        // Exercise scale changes, capture toggles, and explicit invalidations
        // that previously caused HleProvenanceStore::scene_epoch and
        // worker::Shared::scene to drift apart!
        control.set_scale(Some(PresentationGeometryScale::X2));
        let _ = committed.sync();
        control.set_motion_capture_enabled(true);
        committed.sync_capture_generation();
        control.set_motion_capture_enabled(false);
        committed.sync_capture_generation();
        control.set_motion_capture_enabled(true);
        let _ = control.invalidate_scene();
        committed.sync_capture_generation();

        let unified_epoch = control.scene_epoch();
        assert_eq!(
            committed.hle_provenance.scene_epoch(),
            unified_epoch,
            "HleProvenanceStore and worker::Shared MUST share one authoritative SceneEpoch"
        );
        assert!(unified_epoch.get() > 0);

        let script = scene_discriminating_translation_midpoint(0);
        let (prev_snap, curr_snap) =
            script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, true);
        let target_key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalAddress::try_new(0x0010_0000).unwrap(),
            crate::ColorTargetExtent::try_new(320, 240).unwrap(),
            crate::ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let make_pending = |snap: &crate::interpolation::FrameSnapshot, seq: u64| PendingHlePass {
            task_seq: TaskSeq::new(seq),
            ucode: crate::hle::KnownGraphicsUcode::F3dEx2,
            ucode_digest: crate::hle::UcodeDigest::from_text(&[0x42; fn64_runtime::RSP_MEMORY_BANK_SIZE]),
            target_key,
            z_key: None,
            touched_ranges: vec![target_key.range()],
            snapshot_template: snap.clone(),
            replay_pass: Arc::new(HleReplayPass {
                target_key,
                z_key: None,
                clear_rgba: Some([0, 0, 0, 255]),
                ops: Vec::new(),
                hud_suffix_start: None,
                hud_suffix_signature: 1,
                estimated_bytes: 0,
            }),
            pipeline_observation: crate::hle::provenance::HlePipelineObservation {
                active_3d_matrices: std::num::NonZeroU32::new(3).unwrap().get(),
                framebuffer_feedback: false,
                correspondence_unstable: false,
                cpu_skinned_churn: crate::VertexChurnPercent::ZERO,
            },
            provenance_valid: true,
            replay_ops_complete: true,
        };
        let bytes = Arc::new(vec![0u8; 320 * 240 * 2]);
        committed.publish_hle_pass(make_pending(&prev_snap, 1), Arc::clone(&bytes));
        let p0 = committed
            .hle_provenance
            .committed_pass_for_origin(0x0010_0000, |_| true)
            .unwrap()
            .clone();
        let s0 = committed.hle_provenance.freeze_vi_sample(
            &p0,
            RetraceOrdinal::new(1),
            16_666_667,
            crate::ViSwapCount::new(1),
            crate::ViStandard::Ntsc60,
            None,
            false,
            false,
        );
        committed.publish_hle_pass(make_pending(&curr_snap, 2), Arc::clone(&bytes));
        let p1 = committed
            .hle_provenance
            .committed_pass_for_origin(0x0010_0000, |_| true)
            .unwrap()
            .clone();
        let s1 = committed.hle_provenance.freeze_vi_sample(
            &p1,
            RetraceOrdinal::new(2),
            33_333_334,
            crate::ViSwapCount::new(2),
            crate::ViStandard::Ntsc60,
            None,
            false,
            false,
        );
        assert_eq!(s0.snapshot.epoch, unified_epoch);
        assert_eq!(s1.snapshot.epoch, unified_epoch);

        let pair = Arc::new(
            plan_frame_pair(
                Arc::clone(&s0.snapshot),
                Arc::clone(&s1.snapshot),
                &MotionGuardPolicy::v1(),
                &mut PlannerScratch::new(),
                &mut InterpTelemetryCounters::new(),
            )
            .expect("pair plans cleanly with unified epoch"),
        );

        let mut regs = [0u32; fn64_render::ViScanoutRegisters::WORD_COUNT];
        regs[0] = 2;
        regs[1] = 0x0010_0000;
        regs[2] = 320;
        regs[9] = 320;
        regs[10] = 480;
        let native = fn64_render::PresentedPostViField::rgba8888(
            fn64_render::ViPresentation {
                noise_seed: 2,
                scanout: fn64_render::ViScanoutState::Registers(
                    fn64_render::ViScanoutRegisters::from_words(regs),
                ),
                ..Default::default()
            },
            320,
            240,
            vec![0; 320 * 240 * 4],
        )
        .unwrap();

        // Valid motion job with the unified epoch MUST enqueue cleanly!
        let valid_slot = MotionSlotKey {
            epoch: s1.snapshot.epoch,
            prev_seq: TaskSeq::new(1),
            curr_seq: TaskSeq::new(2),
            overlay_rev: OverlayRevision::new(1),
            deadline_index: 1,
        };
        let valid_job = worker::MotionJob {
            epoch: control.0.epoch(),
            slot_key: valid_slot,
            pair: Arc::clone(&pair),
            prev_sample: Arc::clone(&s0),
            curr_sample: Arc::clone(&s1),
            endpoints: MotionEndpoints::SyntheticForWorkerScheduling,
            native: native.share_native_field(),
            alpha: RationalAlpha::try_new(1, 2).unwrap(),
            scale: PresentationGeometryScale::X2,
            msaa: PresentationMsaa::Off,
            force_full_reconstruct: false,
        };
        assert_eq!(
            control.0.submit_motion(valid_job),
            Ok(()),
            "valid motion job after toggle/invalidation MUST be accepted"
        );

        // After a new invalidation, the old epoch MUST be rejected immediately.
        let next_epoch = control.invalidate_scene();
        assert_ne!(next_epoch, unified_epoch);
        let stale_job = worker::MotionJob {
            epoch: control.0.epoch(),
            slot_key: valid_slot,
            pair,
            prev_sample: s0,
            curr_sample: s1,
            endpoints: MotionEndpoints::SyntheticForWorkerScheduling,
            native,
            alpha: RationalAlpha::try_new(1, 2).unwrap(),
            scale: PresentationGeometryScale::X2,
            msaa: PresentationMsaa::Off,
            force_full_reconstruct: false,
        };
        assert_eq!(
            control.0.submit_motion(stale_job),
            Err(MotionRenderRefusal::StaleEpoch),
            "pre-invalidation slot epoch MUST be rejected after invalidate_scene()"
        );
    }

    /// Verify that `invalidate_motion()` and `set_motion_capture_enabled()`
    /// invalidate only motion jobs/epoch without bumping ordinary-HD
    /// `ordinary_scene_epoch()` or discarding ordinary HD worker jobs.
    #[test]
    fn invalidate_motion_cancels_motion_without_dropping_ordinary_hd_job() {
        let control = PresentationGeometryControl::default();
        let hd_epoch_before = control.ordinary_scene_epoch();
        let motion_epoch_before = control.scene_epoch();

        // Toggling motion capture advances motion_epoch ONLY.
        control.set_motion_capture_enabled(true);
        assert_eq!(
            control.ordinary_scene_epoch(),
            hd_epoch_before,
            "enabling motion capture must not bump ordinary HD scene epoch"
        );
        assert_ne!(control.scene_epoch(), motion_epoch_before);

        let motion_epoch_mid = control.invalidate_motion();
        assert_eq!(
            control.ordinary_scene_epoch(),
            hd_epoch_before,
            "invalidate_motion must not bump ordinary HD scene epoch"
        );
        assert_ne!(motion_epoch_mid, motion_epoch_before);

        // Full invalidate_scene (scale/device reset) bumps BOTH.
        let motion_epoch_after = control.invalidate_scene();
        assert_eq!(control.ordinary_scene_epoch(), hd_epoch_before + 1);
        assert_ne!(motion_epoch_after, motion_epoch_mid);
    }
}

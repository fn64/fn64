//! Publication and scanout identity for the optional host-resolution image.

mod detail;
mod gpu_compose;
mod trace;
mod worker;

pub use gpu_compose::GpuComposedImage;
pub use trace::SelectRow as GeometryTraceSelect;

use super::WgpuBackend;
use crate::targets::ResidentColorTarget;
use crate::{
    ColorTargetKey, RawDpcCommandKind as Cmd, RdpState, RetrievedTriangleDraw, TmemGpuProjection,
    TriangleTargetExtent,
};
use fn64_render::PresentationGeometryUnavailable as Refusal;
use fn64_render_ir::{CompletedWrite, ResourceRegion, SubmissionIdentity};
use std::{borrow::Cow, collections::HashMap};

use std::sync::{atomic::Ordering, Arc};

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
}

impl PresentationSpriteFilter {
    const fn from_code(code: u64) -> Self {
        match code {
            1 => Self::Smooth,
            2 => Self::EdgeSmooth,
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

// Stamp layout: bits 0..2 scale code (0 = off), bit 2 compose mode, bits 3..5
// sprite filter, bit 5 MSAA (0 = 4x, 1 = off), bit 6 VI de-blur (0 = off,
// 1 = on), and a generation counter above. Any setting change bumps the
// generation, so a value that toggles away and back never equals a stamp
// captured before.
const STAMP_SCALE_MASK: u64 = 0b000_0011;
const STAMP_MODE_SHIFT: u32 = 2;
const STAMP_MODE_MASK: u64 = 1 << STAMP_MODE_SHIFT;
const STAMP_SPRITE_SHIFT: u32 = 3;
const STAMP_SPRITE_MASK: u64 = 0b11 << STAMP_SPRITE_SHIFT;
const STAMP_MSAA_SHIFT: u32 = 5;
const STAMP_MSAA_MASK: u64 = 1 << STAMP_MSAA_SHIFT;
const STAMP_VI_DEBLUR_SHIFT: u32 = 6;
const STAMP_VI_DEBLUR_MASK: u64 = 1 << STAMP_VI_DEBLUR_SHIFT;
const STAMP_SETTINGS_MASK: u64 =
    STAMP_SCALE_MASK | STAMP_MODE_MASK | STAMP_SPRITE_MASK | STAMP_MSAA_MASK | STAMP_VI_DEBLUR_MASK;
const STAMP_GENERATION: u64 = STAMP_SETTINGS_MASK + 1;
const _: () = assert!(STAMP_SETTINGS_MASK == 0b111_1111);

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
    /// Take a complete image together with the native VI field that produced it.
    pub fn take_completed(&self) -> Option<fn64_render::PresentedPostViField> {
        self.0.take()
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

    /// Bounded diagnostic wait for one exact native field. Player presentation uses take_completed.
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
        });
        true
    }

    /// Diagnostic timing only: rasterize every job even when its draws match the cached image.
    pub fn disable_raster_reuse(&self) {
        self.0.raster_reuse_disabled.store(true, Ordering::Release);
    }

    /// Changing density invalidates every seed and draw accumulated at the old density.
    pub fn set_scale(&self, scale: Option<PresentationGeometryScale>) {
        self.update_settings(STAMP_SCALE_MASK, scale.map_or(0, |value| value as u64));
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
    /// textures and presentation rasters.
    pub fn reload_texture_pack(&self) -> Result<usize, crate::texture_pack::TexturePackError> {
        let count = self.0.texture_pack.reload_overrides()?;
        self.bump_generation();
        Ok(count)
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

    fn bump_generation(&self) {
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

pub(super) struct SharedDevice {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter_info: wgpu::AdapterInfo,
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
    banks: Vec<PublishedBank>,
    /// `(key, generation)` of every resident in the backend's color-target
    /// registry as of the latest publication.
    residents: Vec<(ColorTargetKey, u64)>,
    last_refusal: Refusal,
    worker_started: bool,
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
            banks: Vec::new(),
            residents: Vec::new(),
            last_refusal: Refusal::default(),
            worker_started: false,
            previous_eligible: false,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct MemberPlan {
    stamp: u64,
    kind: MemberKind,
}

#[derive(Clone, Copy)]
enum MemberKind {
    Fill(ColorTargetKey),
    Draw(ColorTargetKey, bool, Option<crate::FillColor>),
    Other,
}

impl MemberPlan {
    pub(super) fn from_decode(
        decoded: &crate::raw_dpc::PlanningDecodedRawDpc,
        state: &RdpState,
        stamp: u64,
        rows: impl Fn(crate::ColorImage) -> u32,
    ) -> Self {
        let mut image = state.color_image();
        let mut target = None;
        let mut fill = false;
        let mut draw = false;
        let mut world = false;
        for cmd in decoded.commands() {
            match cmd.kind() {
                Cmd::SetColorImage(next) => {
                    image = Some(next);
                    continue;
                }
                Cmd::FillRectangle(_) => fill = true,
                Cmd::RawTriangle(_) => {
                    draw = true;
                    world = true
                }
                Cmd::TextureRectangle(_) => draw = true,
                _ => continue,
            }
            let key =
                image.and_then(|image| ColorTargetKey::bind_color_image(image, rows(image)).ok());
            if key.is_none() || target.is_some() && target != key {
                return Self {
                    stamp,
                    kind: MemberKind::Other,
                };
            }
            target = key;
        }
        let kind = match (target, fill, draw) {
            (Some(key), _, _) if key.format() == crate::ColorTargetFormat::Index8 => {
                MemberKind::Other
            }
            (Some(key), true, false) => MemberKind::Fill(key),
            (Some(key), false, true)
                if super::plan::validate_geometry_span_packet(decoded, state, key).is_ok() =>
            {
                MemberKind::Draw(key, world, None)
            }
            (Some(key), true, true) => match preceding_clear(decoded, state, key) {
                Some((value, index))
                    if super::plan::validate_geometry_after_clear(
                        decoded,
                        state,
                        key,
                        Some(index),
                    )
                    .is_ok() =>
                {
                    MemberKind::Draw(key, world, Some(value))
                }
                _ => MemberKind::Other,
            },
            _ => MemberKind::Other,
        };
        Self { stamp, kind }
    }
    pub(super) fn draws(self) -> bool {
        matches!(self.kind, MemberKind::Draw(..))
    }
}

// A packet boundary can fall immediately after the clear or after its first world
// draw. The seed belongs before that draw in both cases, even when it blends.
fn preceding_clear(
    decoded: &crate::raw_dpc::PlanningDecodedRawDpc,
    state: &RdpState,
    key: ColorTargetKey,
) -> Option<(crate::FillColor, usize)> {
    if key.format() != crate::ColorTargetFormat::Rgba16 {
        return None;
    }
    let mut mode = state.other_mode();
    let mut fill_color = state.fill_color();
    let mut value = None;
    let mut next_y = 0;
    for (index, command) in decoded.commands().iter().enumerate() {
        match command.kind() {
            Cmd::SetOtherMode(m) => mode = m,
            Cmd::SetFillColor(color) => fill_color = Some(color),
            Cmd::FillRectangle(rect) => {
                let color = fill_color?;
                if mode.cycle_type() != crate::CycleType::Fill
                    || value.is_some_and(|prior| prior != color)
                {
                    return None;
                }
                let crate::PrimitiveClip::Visible(rect) = crate::resolve_fill_pixel_rectangle(
                    rect.upper_left_x(),
                    rect.upper_left_y(),
                    rect.lower_right_x(),
                    rect.lower_right_y(),
                ) else {
                    return None;
                };
                if rect.x0() != 0
                    || rect.width() != key.extent().width()
                    || rect.y0() != next_y
                    || rect.y1() >= key.extent().height()
                {
                    return None;
                }
                value = Some(color);
                next_y = rect.y1() + 1;
            }
            Cmd::RawTriangle(_) | Cmd::TextureRectangle(_) => {
                return (next_y == key.extent().height()).then_some((value?, index))
            }
            _ => {}
        }
    }
    None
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

enum PreparedGeometry {
    Fill(ColorTargetKey),
    Draw(
        ColorTargetKey,
        bool,
        Option<crate::FillColor>,
        Arc<DrawInputs>,
    ),
}

struct PublishedBank {
    key: ColorTargetKey,
    generation: u64,
    /// The registry resident's bytes at `generation`.
    resident: Arc<Vec<u8>>,
    seed: Arc<Vec<u8>>,
    draws: Arc<Vec<Arc<DrawInputs>>>,
    count: usize,
    has_world: bool,
}

struct DrawInputs {
    triangles: Vec<RetrievedTriangleDraw>,
    tmem: Vec<TmemGpuProjection>,
}

struct PublishedGeometry {
    key: ColorTargetKey,
    generation: u64,
    scale: PresentationGeometryScale,
    mode: PresentationComposeMode,
    seed: Arc<Vec<u8>>,
    draws: Arc<Vec<Arc<DrawInputs>>>,
}

const MAX_FIXTURES: usize = 2048;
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
        let (stamp, scale) = self.requested()?;
        if plan.stamp != stamp {
            return None;
        }
        let op = match plan.kind {
            MemberKind::Fill(key) if extents(key, scale).is_some() => PreparedGeometry::Fill(key),
            MemberKind::Draw(key, world, clear)
                if !triangles.is_empty() && triangles.len() <= MAX_FIXTURES =>
            {
                extents(key, scale)?;
                PreparedGeometry::Draw(
                    key,
                    world,
                    clear,
                    Arc::new(DrawInputs {
                        triangles: triangles.into_owned(),
                        tmem: tmem?.into_owned(),
                    }),
                )
            }
            _ => return None,
        };
        Some(PreparedMember(submission, op))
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
            self.banks.clear();
            self.last_refusal = Refusal::AwaitingPublishedTarget;
            self.stamp = stamp;
        }
        request
    }

    fn control(&self) -> PresentationGeometryControl {
        self.control.clone()
    }

    pub(in crate::production) fn vi_deblur(&self) -> bool {
        self.control.vi_deblur()
    }

    /// Mirror the registry's residents after a publication, and drop every
    /// bank whose key the registry no longer holds: `prepare_field` needs its
    /// exact `(key, generation)` resident, and a returning key resumes above
    /// the retired watermark, so such a bank is never presented again.
    pub(super) fn set_residents(
        &mut self,
        residents: impl IntoIterator<Item = (ColorTargetKey, u64)>,
    ) {
        self.residents.clear();
        self.residents.extend(residents);
        let residents = &self.residents;
        self.banks
            .retain(|bank| residents.iter().any(|(key, _)| *key == bank.key));
    }

    /// Move `submission`'s prepared member out of `preparation` and fold it
    /// into the published banks.
    pub(super) fn publish(
        &mut self,
        preparation: &mut LiveGeometry,
        submission: SubmissionIdentity,
        resident: &ResidentColorTarget,
        writes: &[CompletedWrite],
    ) {
        if preparation.sync().is_none() || self.sync().is_none() {
            return;
        }
        let key = resident.key();
        let generation = resident.generation().get();
        // An overlapping rebind invalidates the old bank even when it has a different width or format.
        self.banks.retain(|bank| {
            bank.key == key
                || bank.key.range().end() <= key.address().get()
                || key.range().end() <= bank.key.address().get()
        });
        let op = preparation.pending.remove(&submission);
        let mut seed_draw = None;
        let resident_bytes = || {
            Arc::new(
                resident
                    .try_device_bytes()
                    .expect("publish_raw_dpc materialized deferred resident before geometry.publish")
                    .device_bytes()
                    .to_vec(),
            )
        };
        let seed = match &op {
            Some(PreparedGeometry::Fill(planned))
                if *planned == key && complete_fill(key, writes) =>
            {
                let bytes = resident_bytes();
                Some((Arc::clone(&bytes), bytes))
            }
            Some(PreparedGeometry::Draw(planned, world, Some(clear), inputs))
                if *planned == key && complete_fill(key, writes) =>
            {
                seed_draw = Some((*world, Arc::clone(inputs)));
                Some((Arc::new(rgba16_clear_seed(key, *clear)), resident_bytes()))
            }
            _ => None,
        };
        if let Some((seed, resident)) = seed {
            self.banks.retain(|bank| bank.key != key);
            let (has_world, draws, count) = match seed_draw {
                Some((world, inputs)) => {
                    let count = inputs.triangles.len();
                    (world, vec![inputs], count)
                }
                None => (false, Vec::new(), 0),
            };
            self.banks.push(PublishedBank {
                key,
                generation,
                resident,
                seed,
                draws: Arc::new(draws),
                count,
                has_world,
            });
            return;
        }
        match op {
            Some(PreparedGeometry::Draw(planned, world, None, inputs)) if planned == key => {
                if let Some(bank) = self.banks.iter_mut().find(|bank| {
                    bank.key == key
                        && bank.generation.checked_add(1) == Some(generation)
                        && bank.count + inputs.triangles.len() <= MAX_FIXTURES
                }) {
                    bank.generation = generation;
                    bank.resident = resident_bytes();
                    bank.count += inputs.triangles.len();
                    Arc::make_mut(&mut bank.draws).push(inputs);
                    bank.has_world |= world;
                    return;
                }
                self.reject(key);
            }
            _ => self.reject(key),
        }
    }
    fn reject(&mut self, key: ColorTargetKey) {
        self.banks.retain(|bank| bank.key != key);
        self.last_refusal = Refusal::UnsupportedTask;
    }
    pub(super) fn finish_unpublished(
        &mut self,
        preparation: &mut LiveGeometry,
        submission: SubmissionIdentity,
    ) {
        if let Some(op) = preparation.pending.remove(&submission) {
            let key = match op {
                PreparedGeometry::Fill(key) | PreparedGeometry::Draw(key, ..) => key,
            };
            self.reject(key);
        }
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

fn physical_bytes_match(
    key: ColorTargetKey,
    bytes: &[u8],
    memory: &fn64_runtime::PhysicalRdramRead<'_>,
) -> bool {
    if key.range().end() as usize > memory.len() || key.range().len() as usize != bytes.len() {
        return false;
    }
    let start = key.address().get();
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

impl CommittedGeometry {
    fn prepare_field(
        &mut self,
        field: &fn64_render::PresentedPostViField,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
    ) -> Result<worker::Job, Refusal> {
        let (stamp, scale) = self.sync().ok_or(Refusal::NotRequested)?;
        let vi = field.presentation();
        let regs = vi.scanout.registers().ok_or(Refusal::UnsupportedScanout)?;
        if vi.blanked || vi.fade.is_some() || vi.repeat_line || regs.resample().field.interlaced() {
            return Err(Refusal::UnsupportedScanout);
        }
        let bank = self
            .banks
            .iter_mut()
            .find(|bank| {
                bank.key.address().get() <= regs.origin()
                    && regs.origin() < bank.key.range().end()
                    && bank.key.extent().width() == regs.width()
            })
            .ok_or(self.last_refusal)?;
        let mode = stamp_mode(stamp);
        if !detail::supports(field, bank.key, scale.factor(), mode) {
            return Err(Refusal::UnsupportedScanout);
        }
        if !bank.has_world {
            return Err(Refusal::AwaitingPublishedTarget);
        }
        if !self.residents.contains(&(bank.key, bank.generation)) {
            return Err(Refusal::AwaitingPublishedTarget);
        }
        if !physical_bytes_match(bank.key, &bank.resident, memory) {
            return Err(Refusal::GuestFramebufferChanged);
        }
        let geometry = PublishedGeometry {
            key: bank.key,
            generation: bank.generation,
            scale,
            mode,
            seed: Arc::clone(&bank.seed),
            draws: Arc::clone(&bank.draws),
        };
        // Settings can change on the host while the retrace verifies guest bytes.
        let epoch = self.control().0.epoch();
        if epoch.scale != stamp {
            return Err(Refusal::SettingChanged);
        }
        Ok(worker::Job {
            epoch,
            native: field.share_native_field(),
            geometry,
        })
    }

    /// Offer one post-VI field; `None` when no scale is requested.
    pub(super) fn offer_field(
        &mut self,
        field: &fn64_render::PresentedPostViField,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
    ) -> Option<Refusal> {
        self.sync()?;
        Some(self.offer_synced_field(field, memory))
    }

    fn offer_synced_field(
        &mut self,
        field: &fn64_render::PresentedPostViField,
        memory: &fn64_runtime::PhysicalRdramRead<'_>,
    ) -> Refusal {
        let job = match self.prepare_field(field, memory) {
            Ok(job) => job,
            Err(reason) => {
                trace::record(
                    trace::Kind::OfferRefused,
                    field.presentation().noise_seed,
                    reason as u64,
                    trace::NONE,
                );
                if self.previous_eligible {
                    self.control().0.invalidate_scene();
                    self.previous_eligible = false;
                }
                return reason;
            }
        };
        let control = self.control();
        self.previous_eligible = true;
        if let Err(reason) = control.0.submit(job) {
            return reason;
        }
        if !self.worker_started {
            if let Err(reason) = control.0.start(worker_renderer(Arc::clone(&control.0))) {
                control.0.close();
                return reason;
            }
            self.worker_started = true;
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
    }) = device
    {
        return crate::TrianglePipelineRenderer::from_shared_device(device, queue, adapter_info)
            .map_err(|error| {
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

/// The last raster, resident in the pipeline's retained span color. A later
/// field of the same scene composes against it without rasterizing again.
struct CachedRaster {
    stamp: u64,
    key: ColorTargetKey,
    generation: u64,
    draws: Arc<Vec<Arc<DrawInputs>>>,
    color: wgpu::Texture,
}

fn worker_renderer(
    shared: Arc<worker::Shared>,
) -> impl FnMut(worker::Job) -> fn64_render::PresentedPostViField {
    let mut pipe: Option<Result<Box<crate::TrianglePipelineRenderer>, Refusal>> = None;
    let mut composer: Option<gpu_compose::GpuComposer> = None;
    let mut cached: Option<CachedRaster> = None;
    move |job| {
        let worker::Job {
            epoch,
            mut native,
            geometry,
        } = job;
        let image = (|| {
            let pipeline = pipe
                .get_or_insert_with(|| open_worker_pipeline(&shared))
                .as_mut()
                .map_err(|err| *err)?;
            let (_, extent) =
                extents(geometry.key, geometry.scale).ok_or(Refusal::UnsupportedScanout)?;
            if pipeline.geometry_span_key().is_some()
                || !pipeline.supports_geometry_replay_extent(extent)
            {
                return Err(Refusal::GpuRenderFailed);
            }
            let scale = geometry.scale.factor();
            let tables = detail::tables(&native, geometry.key, scale, geometry.mode)?;
            if (tables.geometry_width, tables.geometry_height) != (extent.width, extent.height) {
                return Err(Refusal::UnsupportedScanout);
            }
            let composer = composer.get_or_insert_with(|| {
                gpu_compose::GpuComposer::new(
                    pipeline.device(),
                    pipeline.queue(),
                    pipeline.poll_timeout(),
                )
            });
            let prepared = composer.prepare(native.rgba8(), &tables, scale);
            let reuse = !shared.raster_reuse_disabled.load(Ordering::Acquire)
                && cached.as_ref().is_some_and(|cached| {
                    cached.stamp == epoch.scale
                        && cached.key == geometry.key
                        && cached.generation == geometry.generation
                        && Arc::ptr_eq(&cached.draws, &geometry.draws)
                });
            if reuse {
                trace::record(trace::Kind::Raster, native.presentation().noise_seed, 0, 1);
                if pipeline.poisoned().is_some() {
                    return Err(Refusal::GpuRenderFailed);
                }
                composer.submit(&cached.as_ref().unwrap().color, &prepared);
            } else {
                // The next raster overwrites the retained span color in place.
                cached = None;
                let mut fixtures = Vec::new();
                let extents = extents(geometry.key, geometry.scale);
                for member in geometry.draws.iter() {
                    fixtures.extend(
                        WgpuBackend::collect_geometry_fixtures(
                            member.triangles.clone(),
                            Some(member.tmem.clone()),
                            extents,
                        )
                        .map_err(|_| Refusal::UnsupportedTask)?,
                    );
                }
                // Only this host-resolution raster resamples sprites; the
                // guest-path fixtures above are built with the filter off.
                let sprite_filter = stamp_sprite_filter(epoch.scale);
                for fixture in &mut fixtures {
                    fixture.sprite_filter = sprite_filter;
                }
                let expanded;
                let seed = match uniform_seed(&geometry) {
                    Some(rgba) => crate::targets::GeometrySpanSeed::Uniform(rgba),
                    None => {
                        expanded = expand_seed(&geometry, scale);
                        crate::targets::GeometrySpanSeed::Pixels(&expanded)
                    }
                };
                pipeline.begin_geometry_span(geometry.key, extent, seed);
                let raster_started = trace::armed().then(std::time::Instant::now);
                let msaa = stamp_msaa(epoch.scale);
                let result = WgpuBackend::submit_presentation_geometry_resident(
                    pipeline,
                    &fixtures,
                    msaa,
                    Some(&shared.texture_pack),
                    |encoder, color| composer.encode(encoder, color, &prepared),
                );
                pipeline.reset_geometry_span();
                if let Some(started) = raster_started {
                    trace::record(
                        trace::Kind::Raster,
                        native.presentation().noise_seed,
                        started.elapsed().as_nanos() as u64,
                        0,
                    );
                }
                let color = result.map_err(|_| Refusal::GpuRenderFailed)?;
                cached = Some(CachedRaster {
                    stamp: epoch.scale,
                    key: geometry.key,
                    generation: geometry.generation,
                    draws: Arc::clone(&geometry.draws),
                    color,
                });
            }
            fn64_render::PresentationGeometry::resident(
                tables.origin,
                scale,
                tables.native_width * scale,
                tables.native_height * scale,
                prepared.output,
            )
            .map_err(|_| Refusal::UnsupportedScanout)
        })();
        native.set_presentation_geometry(image);
        native
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        use PresentationSpriteFilter::{EdgeSmooth, Off, Smooth};
        let state = LiveGeometry::default();
        let control = state.control();
        assert_eq!(control.compose_mode(), Direct);
        assert_eq!(control.sprite_filter(), Off);
        let mut seen = std::collections::HashSet::new();
        for scale in [X2, X4, X8] {
            control.set_scale(Some(scale));
            for mode in [Direct, NativeMean, Direct] {
                control.set_compose_mode(mode);
                for filter in [Off, Smooth, EdgeSmooth, Off, EdgeSmooth] {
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
        control.set_sprite_filter(EdgeSmooth);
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
            &bytes,
            &fn64_runtime::PhysicalRdramRead::from_storage(&storage)
        ));
        storage[0x107 ^ 3] ^= 1;
        assert!(!physical_bytes_match(
            key,
            &bytes,
            &fn64_runtime::PhysicalRdramRead::from_storage(&storage)
        ));
    }
}

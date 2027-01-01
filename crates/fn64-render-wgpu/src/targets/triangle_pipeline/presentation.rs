use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, OnceLock};

use super::device::{alpha_only_sprite_kept, create_triangle_pipelines, prepare_triangle_fragment_wgsl};
use super::fixture_upload::FixtureLayout;
use super::hd_textures::HdTextureGpuCache;
use super::host_replay::{HostDrawState, HostPipelines, HostReplay};
use super::params::validate_triangle_extent;
use super::readback::{map_and_read, CALLBACK_TIMEOUT};
use super::submit::{FixturePipelineKind, FixtureRunTargets, HdBindGroups};
use super::{
    PresentationRaster, PresentationStatusCheck, PresentationStatusFailure, TriangleFixture,
    TrianglePipelineError, TrianglePipelineRenderer, TriangleTargetExtent, COLOR_FORMAT,
    DEPTH_FORMAT,
};
use crate::pipeline_timing::PipelineDevice;
use crate::shader_manifest::{
    host_replay_fragment_fast_wgsl, host_replay_fragment_wgsl,
    presentation_triangle_fragment_wgsl, PRESENTATION_HOST_SOLID_FRAGMENT_WGSL,
    PRESENTATION_HOST_VERTEX_WGSL, PRESENTATION_MSAA_SEED_WGSL, TRIANGLE_PIPELINE_VERTEX_WGSL,
};
use crate::targets::ColorTargetKey;
use crate::texture_pack::TexturePackControl;
use crate::vi_scanout::gpu::GpuViScanoutPass;
use crate::vi_scanout::pass::{
    GpuFramebufferHandle, PresentTarget, ReadbackPolicy, ViDimensions, ViFilterConfig,
    ViPixelFormat, ViScanoutRequest, ViScanoutSource,
};

/// Presentation rasters resolve multisampled silhouettes into the
/// single-sample geometry color. Guest-memory draws stay single-sampled.
const PRESENTATION_SAMPLE_COUNT: u32 = 4;
/// Only the red status channel is written; one byte per sample suffices.
const PRESENTATION_STATUS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;

/// Presentation-only UV domain and attachment-to-guest pixel scale for a
/// `TextureRectangle` draw at `scale > 1`:
/// - `uv_bounds` holds `[min_u, min_v, max_u, max_v]` in raw S10.5 units.
///   For bilinear rectangles this is the exact `1x` sampled span (preventing
///   subpixel extrapolation across wrapping tile seams); for point-sampled
///   rectangles with a sprite filter it is the exact subpixel span (preventing
///   filter neighbor taps from crossing into adjacent atlas sprites or
///   wrapping across tile seams).
/// - `rect_scale` holds `[scale_x, scale_y]` so bilinear rectangles center on
///   guest pixel centers (`-0.5 * scale * dUV`) instead of shifting left/up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct RectPresentationBounds {
    pub(super) uv_bounds: [f32; 4],
    pub(super) rect_scale: [f32; 2],
}

pub(super) fn rect_presentation_uv_bounds(f: &TriangleFixture) -> Option<RectPresentationBounds> {
    if !f.is_rect {
        return None;
    }
    let res_x = f.raster_params.resolution[0];
    let res_y = f.raster_params.resolution[1];
    if !res_x.is_finite() || !res_y.is_finite() || res_x <= 0.0 || res_y <= 0.0 {
        return None;
    }
    let scale_x = f.extent.width as f32 / res_x;
    let scale_y = f.extent.height as f32 / res_y;
    if !scale_x.is_finite()
        || !scale_y.is_finite()
        || scale_x <= 0.0
        || scale_y <= 0.0
        || (scale_x <= 1.0 && scale_y <= 1.0)
    {
        return None;
    }
    let guest_w = (f.raster_params.screen_scale[0] * res_x).abs();
    let guest_h = (f.raster_params.screen_scale[1] * res_y).abs();
    if !guest_w.is_finite() || !guest_h.is_finite() || guest_w <= 0.0 || guest_h <= 0.0 {
        return None;
    }
    // Each triangle of an axis-aligned NDC rectangle (corners in {-1, +1}) has
    // one horizontal edge (|dx| == 2, dy == 0) and one vertical edge
    // (dx == 0, |dy| == 2).
    let mut duv_dx_guest: Option<[f32; 2]> = None;
    let mut duv_dy_guest: Option<[f32; 2]> = None;
    for i in 0..3 {
        let a = f.vertices[i];
        let b = f.vertices[(i + 1) % 3];
        let dx = b.position[0] - a.position[0];
        let dy = b.position[1] - a.position[1];
        if dx.abs() > 1.0 && dy.abs() < 1e-4 {
            let sign = dx.signum();
            duv_dx_guest = Some([
                sign * (b.uv[0] - a.uv[0]) / guest_w,
                sign * (b.uv[1] - a.uv[1]) / guest_w,
            ]);
        } else if dy.abs() > 1.0 && dx.abs() < 1e-4 {
            // NDC Y points up (+1 = top, -1 = bottom), so +guest_y is -dy.
            let sign = -dy.signum();
            duv_dy_guest = Some([
                sign * (b.uv[0] - a.uv[0]) / guest_h,
                sign * (b.uv[1] - a.uv[1]) / guest_h,
            ]);
        }
    }
    let (duv_dx, duv_dy) = (duv_dx_guest?, duv_dy_guest?);
    let v0 = f.vertices[0];
    let fx0 = (v0.position[0] + 1.0) * 0.5;
    let fy0 = (1.0 - v0.position[1]) * 0.5;
    let uv_ul = [
        v0.uv[0] - fx0 * guest_w * duv_dx[0] - fy0 * guest_h * duv_dy[0],
        v0.uv[1] - fx0 * guest_w * duv_dx[1] - fy0 * guest_h * duv_dy[1],
    ];
    let span_x = (guest_w - 1.0).max(0.0);
    let span_y = (guest_h - 1.0).max(0.0);
    let uv_lr = [
        uv_ul[0] + span_x * duv_dx[0] + span_y * duv_dy[0],
        uv_ul[1] + span_x * duv_dx[1] + span_y * duv_dy[1],
    ];
    let uv_bounds = [
        uv_ul[0].min(uv_lr[0]),
        uv_ul[1].min(uv_lr[1]),
        uv_ul[0].max(uv_lr[0]),
        uv_ul[1].max(uv_lr[1]),
    ];
    if !uv_bounds.iter().all(|v| v.is_finite()) {
        return None;
    }
    Some(RectPresentationBounds {
        uv_bounds,
        rect_scale: [scale_x, scale_y],
    })
}

pub(super) struct GeometrySpanTargets {
    key: ColorTargetKey,
    pub(super) extent: TriangleTargetExtent,
    pub(super) color: wgpu::Texture,
    pub(super) depth: wgpu::Texture,
    /// A uniform seed is cleared by the span's first submission instead of uploaded.
    pub(super) pending_clear: Option<wgpu::Color>,
    pub(super) draws: usize,
    /// True once a presentation raster draw has run in this span; prevents
    /// mixing exact single-sample draws and presentation draws in either order.
    pub(super) presentation: bool,
    /// The presentation multisample attachments, not `depth`, hold this span's
    /// current samples and depth.
    pub(super) multisampled: bool,
}

/// Initial color for a host-resolution geometry span.
pub(crate) enum GeometrySpanSeed<'a> {
    /// Tightly packed RGBA8, one value per target pixel.
    Pixels(&'a [u8]),
    /// One RGBA8 value covering every target pixel.
    Uniform([u8; 4]),
}

/// Span attachments retained across spans of one extent, so a steady stream
/// of same-sized presentation rasters allocates no textures or seed bind groups.
/// `color_view` is stored alongside `color` so `seed_bind_group` is structurally
/// bound to this exact texture.
pub(super) struct RetainedSpanTargets {
    extent: TriangleTargetExtent,
    color: wgpu::Texture,
    color_view: wgpu::TextureView,
    depth: wgpu::Texture,
    seed_bind_group: Option<wgpu::BindGroup>,
    samples: Option<(wgpu::TextureView, wgpu::TextureView)>,
}

/// All attachments needed to continue a replay. Status and upload buffers
/// remain on the renderer, shared by the serially retired submissions.
pub(crate) struct ReplaySpan {
    span: GeometrySpanTargets,
    retained: RetainedSpanTargets,
}

impl ReplaySpan {
    pub(crate) fn color(&self) -> &wgpu::Texture {
        &self.span.color
    }
}

/// Completely separate, fenced scratch attachments owned by 120 Hz motion
/// replay. Structurally disjoint from `geometry_span` and `retained_span_targets`
/// so motion scratch rendering can NEVER mutate `#1235` retained banks or reuse
/// endpoint depth/unresolved samples.
pub(crate) struct MotionScratchSpan {
    extent: TriangleTargetExtent,
    msaa: crate::PresentationMsaa,
    color: wgpu::Texture,
    color_view: wgpu::TextureView,
    depth_view: wgpu::TextureView,
    samples: Option<(wgpu::TextureView, wgpu::TextureView)>,
    byte_cost: u64,
}

impl MotionScratchSpan {
    pub(crate) const fn extent(&self) -> TriangleTargetExtent {
        self.extent
    }

    pub(crate) const fn msaa(&self) -> crate::PresentationMsaa {
        self.msaa
    }

    pub(crate) const fn byte_cost(&self) -> u64 {
        self.byte_cost
    }
}

enum NonblockingStatusSlot {
    Acquired {
        slot_idx: usize,
        buffer: wgpu::Buffer,
        deferred_failure: Option<PresentationStatusFailure>,
    },
    Busy {
        deferred_failure: Option<PresentationStatusFailure>,
    },
}

const PRESENTATION_STATUS_RING_SLOTS: usize = 3;

enum StatusReadbackSlotState {
    Idle,
    Pending(mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>),
}

struct StatusReadbackSlot {
    buffer: wgpu::Buffer,
    state: StatusReadbackSlotState,
}

/// Pooled ring of 4-byte status readback buffers enabling zero-stall
/// `ReadbackPolicy::AsyncDeferred` presentation submits.
struct StatusReadbackRing {
    slots: [StatusReadbackSlot; PRESENTATION_STATUS_RING_SLOTS],
    next_slot: usize,
}

impl StatusReadbackRing {
    fn new(device: &wgpu::Device) -> Self {
        let slots = std::array::from_fn(|i| StatusReadbackSlot {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&format!("fn64-presentation-status-ring-{i}")),
                size: 4,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            state: StatusReadbackSlotState::Idle,
        });
        Self {
            slots,
            next_slot: 0,
        }
    }

    /// Non-blocking poll and drain of any completed ring slots. Returns the
    /// first non-OK failure observed among completed slots, if any.
    fn drain_ready(
        &mut self,
        device: &wgpu::Device,
    ) -> Result<Option<PresentationStatusFailure>, TrianglePipelineError> {
        let _ = device.poll(wgpu::PollType::Poll);
        let mut first_failure = None;
        for slot in &mut self.slots {
            let ready = match &slot.state {
                StatusReadbackSlotState::Idle => None,
                StatusReadbackSlotState::Pending(rx) => match rx.try_recv() {
                    Ok(res) => Some(res),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        slot.state = StatusReadbackSlotState::Idle;
                        slot.buffer.unmap();
                        if first_failure.is_some() {
                            return Ok(first_failure);
                        }
                        return Err(TrianglePipelineError::Readback(
                            "deferred presentation status callback disconnected".into(),
                        ));
                    }
                },
            };
            if let Some(map_res) = ready {
                slot.state = StatusReadbackSlotState::Idle;
                if let Err(err) = map_res {
                    slot.buffer.unmap();
                    if first_failure.is_some() {
                        return Ok(first_failure);
                    }
                    return Err(TrianglePipelineError::Readback(err.to_string()));
                }
                let packed = {
                    let slice = slot.buffer.slice(..4);
                    let mapped = match slice.get_mapped_range() {
                        Ok(mapped) => mapped,
                        Err(err) => {
                            slot.buffer.unmap();
                            return Err(TrianglePipelineError::Readback(err.to_string()));
                        }
                    };
                    u32::from_le_bytes(mapped[..4].try_into().expect("four status bytes"))
                };
                slot.buffer.unmap();
                if first_failure.is_none() && packed != PRESENTATION_STATUS_ALL_OK {
                    first_failure = Some(PresentationStatusFailure {
                        pixel: (packed >> 8) as usize,
                        status: packed & 0xff,
                    });
                }
            }
        }
        Ok(first_failure)
    }

    /// Blocking drain of all pending ring slots before replacing or retiring
    /// presentation resources so no in-flight failure is ever discarded.
    fn drain_all_blocking(
        &mut self,
        device: &wgpu::Device,
        poll_timeout: std::time::Duration,
        sync_wait_count: &mut u64,
    ) -> Result<Option<PresentationStatusFailure>, TrianglePipelineError> {
        let has_pending = self
            .slots
            .iter()
            .any(|slot| matches!(slot.state, StatusReadbackSlotState::Pending(_)));
        if !has_pending {
            return Ok(None);
        }
        *sync_wait_count += 1;
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(poll_timeout),
            })
            .map_err(|err| TrianglePipelineError::Readback(err.to_string()))?;
        let mut first_failure = None;
        for idx in 0..PRESENTATION_STATUS_RING_SLOTS {
            let slot = &mut self.slots[idx];
            let prev = std::mem::replace(&mut slot.state, StatusReadbackSlotState::Idle);
            if let StatusReadbackSlotState::Pending(rx) = prev {
                let map_res = match rx.recv_timeout(CALLBACK_TIMEOUT) {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(err)) => Err(TrianglePipelineError::Readback(err.to_string())),
                    Err(_) => Err(TrianglePipelineError::Readback(
                        "status ring drain timeout".into(),
                    )),
                };
                if let Err(err) = map_res {
                    for rem in &mut self.slots[idx..] {
                        rem.state = StatusReadbackSlotState::Idle;
                        rem.buffer.unmap();
                    }
                    return Err(err);
                }
                let packed = {
                    let slice = slot.buffer.slice(..4);
                    let mapped = match slice.get_mapped_range() {
                        Ok(mapped) => mapped,
                        Err(err) => {
                            for rem in &mut self.slots[idx..] {
                                rem.state = StatusReadbackSlotState::Idle;
                                rem.buffer.unmap();
                            }
                            return Err(TrianglePipelineError::Readback(err.to_string()));
                        }
                    };
                    u32::from_le_bytes(mapped[..4].try_into().expect("four status bytes"))
                };
                slot.buffer.unmap();
                if first_failure.is_none() && packed != PRESENTATION_STATUS_ALL_OK {
                    first_failure = Some(PresentationStatusFailure {
                        pixel: (packed >> 8) as usize,
                        status: packed & 0xff,
                    });
                }
            }
        }
        Ok(first_failure)
    }

    /// Pick an idle slot without blocking when one is free. If all slots are
    /// still in flight, waits once for the oldest slot to complete and drains it.
    fn acquire_slot(
        &mut self,
        device: &wgpu::Device,
        poll_timeout: std::time::Duration,
        sync_wait_count: &mut u64,
    ) -> Result<(usize, wgpu::Buffer, Option<PresentationStatusFailure>), TrianglePipelineError> {
        let mut deferred_failure = self.drain_ready(device)?;
        for offset in 0..PRESENTATION_STATUS_RING_SLOTS {
            let idx = (self.next_slot + offset) % PRESENTATION_STATUS_RING_SLOTS;
            if matches!(self.slots[idx].state, StatusReadbackSlotState::Idle) {
                self.next_slot = (idx + 1) % PRESENTATION_STATUS_RING_SLOTS;
                return Ok((idx, self.slots[idx].buffer.clone(), deferred_failure));
            }
        }
        // All ring slots are still in flight (e.g. back-to-back unpaced bursts
        // deeper than PRESENTATION_STATUS_RING_SLOTS); wait once for the oldest slot.
        let idx = self.next_slot;
        self.next_slot = (idx + 1) % PRESENTATION_STATUS_RING_SLOTS;
        *sync_wait_count += 1;
        if let Err(err) = device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(poll_timeout),
        }) {
            for slot in &mut self.slots {
                slot.state = StatusReadbackSlotState::Idle;
                slot.buffer.unmap();
            }
            return Err(TrianglePipelineError::Readback(err.to_string()));
        }
        let slot = &mut self.slots[idx];
        let prev = std::mem::replace(&mut slot.state, StatusReadbackSlotState::Idle);
        if let StatusReadbackSlotState::Pending(rx) = prev {
            let map_res = match rx.recv_timeout(CALLBACK_TIMEOUT) {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(TrianglePipelineError::Readback(err.to_string())),
                Err(_) => Err(TrianglePipelineError::Readback(
                    "status ring map timeout".into(),
                )),
            };
            if let Err(err) = map_res {
                slot.buffer.unmap();
                return Err(err);
            }
            let packed = {
                let slice = slot.buffer.slice(..4);
                let mapped = match slice.get_mapped_range() {
                    Ok(mapped) => mapped,
                    Err(err) => {
                        slot.buffer.unmap();
                        return Err(TrianglePipelineError::Readback(err.to_string()));
                    }
                };
                u32::from_le_bytes(mapped[..4].try_into().expect("four status bytes"))
            };
            slot.buffer.unmap();
            if deferred_failure.is_none() && packed != PRESENTATION_STATUS_ALL_OK {
                deferred_failure = Some(PresentationStatusFailure {
                    pixel: (packed >> 8) as usize,
                    status: packed & 0xff,
                });
            }
        }
        Ok((idx, self.slots[idx].buffer.clone(), deferred_failure))
    }

    fn arm_pending(&mut self, idx: usize) {
        let slot = &mut self.slots[idx];
        let (tx, rx) = mpsc::sync_channel(1);
        slot.buffer
            .slice(..4)
            .map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx.try_send(res);
            });
        slot.state = StatusReadbackSlotState::Pending(rx);
    }

    fn has_pending(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| matches!(slot.state, StatusReadbackSlotState::Pending(_)))
    }

    /// Non-blocking status ring reservation for 120 Hz motion scratch replay.
    /// Polls with `PollType::Poll` only — NEVER calls `PollType::Wait`.
    /// Returns [`NonblockingStatusSlot::Busy`] when all ring slots are still in
    /// flight so the caller refuses the optional motion slot immediately.
    fn try_acquire_slot_nonblocking(
        &mut self,
        device: &wgpu::Device,
    ) -> Result<NonblockingStatusSlot, TrianglePipelineError> {
        let deferred_failure = self.drain_ready(device)?;
        for offset in 0..PRESENTATION_STATUS_RING_SLOTS {
            let idx = (self.next_slot + offset) % PRESENTATION_STATUS_RING_SLOTS;
            if matches!(self.slots[idx].state, StatusReadbackSlotState::Idle) {
                self.next_slot = (idx + 1) % PRESENTATION_STATUS_RING_SLOTS;
                return Ok(NonblockingStatusSlot::Acquired {
                    slot_idx: idx,
                    buffer: self.slots[idx].buffer.clone(),
                    deferred_failure,
                });
            }
        }
        Ok(NonblockingStatusSlot::Busy { deferred_failure })
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    fn saturate_slots_leaving_free_for_test(
        &mut self,
        leave_free: usize,
    ) -> Vec<mpsc::SyncSender<Result<(), wgpu::BufferAsyncError>>> {
        let occupy = PRESENTATION_STATUS_RING_SLOTS.saturating_sub(leave_free);
        let mut senders = Vec::with_capacity(occupy);
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if idx < occupy {
                let (tx, rx) = mpsc::sync_channel(1);
                slot.state = StatusReadbackSlotState::Pending(rx);
                senders.push(tx);
            } else {
                slot.state = StatusReadbackSlotState::Idle;
            }
        }
        self.next_slot = occupy % PRESENTATION_STATUS_RING_SLOTS;
        senders
    }
}

enum MotionResourcesReady {
    /// `self.presentation_resources` now matches `(extent, msaa)` and is ready
    /// to bind. Carries any deferred failure drained while checking old slots.
    Ready(Option<PresentationStatusFailure>),
    /// Existing resources had a different `(extent, msaa)` AND still had
    /// pending async slots while surfacing a deferred failure — caller MUST
    /// report the failure immediately and NEVER proceed with the mismatched
    /// `status_view`.
    DeferredFailureStop(PresentationStatusFailure),
}

/// Checked auxiliary GPU byte cost for `PresentationRasterResources`
/// (`status_view` + framebuffer snapshot buffer + status reduction buffers).
pub(crate) fn checked_motion_presentation_resources_aux_bytes(
    extent: TriangleTargetExtent,
    msaa: crate::PresentationMsaa,
) -> Option<u64> {
    let status_bytes = u64::from(extent.width)
        .checked_mul(u64::from(extent.height))?
        .checked_mul(u64::from(msaa.sample_count()))?;
    let row_bytes = extent.width.checked_mul(4)?;
    let padded_bytes_per_row = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let snapshot_bytes = u64::from(padded_bytes_per_row).checked_mul(u64::from(extent.height))?;
    // first_failure (4) + first_failure_readback (4) + 3 ring slots (12) = 20 B.
    let status_bufs = 8u64 + (PRESENTATION_STATUS_RING_SLOTS as u64) * 4;
    status_bytes
        .checked_add(snapshot_bytes)?
        .checked_add(status_bufs)
}

/// Presentation-raster resources retained for one `(extent, msaa)` pair:
/// sample-matched status attachment, framebuffer-read snapshot and status reduction.
pub(super) struct PresentationRasterResources {
    extent: TriangleTargetExtent,
    msaa: crate::PresentationMsaa,
    status_view: wgpu::TextureView,
    snapshot: wgpu::Buffer,
    first_failure: wgpu::Buffer,
    first_failure_readback: wgpu::Buffer,
    status_ring: StatusReadbackRing,
    reduce_bind_group: wgpu::BindGroup,
}

/// 4× multisampled and 1× single-sample presentation triangle variants, the
/// presentation-only `@group(1)` HD texture cache, and the pass that
/// replicates a single-sample seed into every 4× sample.
pub(super) struct PresentationPipelines {
    triangles_vertex: Option<wgpu::ShaderModule>,
    triangles_fragment: Option<wgpu::ShaderModule>,
    triangles_4x: Option<[wgpu::RenderPipeline; 4]>,
    triangles_1x: Option<[wgpu::RenderPipeline; 4]>,
    pub(super) hd_textures: HdTextureGpuCache,
    seed: wgpu::RenderPipeline,
    layout: wgpu::PipelineLayout,
    host_vertex: OnceLock<wgpu::ShaderModule>,
    host_solid: OnceLock<wgpu::ShaderModule>,
    host_fast: OnceLock<wgpu::ShaderModule>,
    /// Per-`PresentationSpriteFilter` specialized full/status fragment modules
    /// (`[Off, Smooth, EdgeSmooth, Smart2d]`) so unused sprite filters are dead-
    /// stripped instead of compiling all three into every pipeline.
    host_sprite: [OnceLock<wgpu::ShaderModule>; 4],
    /// Host-replay pipelines for `(multisampled, with_status)` combinations,
    /// each built at its first use and kept for the renderer's life.
    host: [Option<HostPipelines>; 4],
}

/// Cap parallel pipeline compilation workers so multi-pipeline cold frames
/// saturate available CPU cores without spawning unbounded threads.
const MAX_PARALLEL_PIPELINE_WORKERS: usize = 8;

fn parallel_compile_worker_count(backend: wgpu::Backend, missing_count: usize) -> usize {
    // Metal shares one compiled MTLLibrary across variants and macOS
    // `MTLCompilerFSCache` can crash under high compile concurrency, so keep
    // Metal pipeline compilation serial on the calling thread.
    if backend == wgpu::Backend::Metal || missing_count <= 1 {
        return 1;
    }
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(missing_count)
        .min(MAX_PARALLEL_PIPELINE_WORKERS)
}

fn ensure_host_fragment_module<'a>(
    device: &wgpu::Device,
    host_solid: &'a OnceLock<wgpu::ShaderModule>,
    host_fast: &'a OnceLock<wgpu::ShaderModule>,
    host_sprite: &'a [OnceLock<wgpu::ShaderModule>; 4],
    module_kind: super::host_replay::HostShaderModule,
) -> &'a wgpu::ShaderModule {
    match module_kind {
        super::host_replay::HostShaderModule::Solid => host_solid.get_or_init(|| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64-host-replay-fragment-solid"),
                source: wgpu::ShaderSource::Wgsl(PRESENTATION_HOST_SOLID_FRAGMENT_WGSL.into()),
            })
        }),
        super::host_replay::HostShaderModule::Fast => host_fast.get_or_init(|| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64-host-replay-fragment-fast"),
                source: wgpu::ShaderSource::Wgsl(host_replay_fragment_fast_wgsl().into()),
            })
        }),
        super::host_replay::HostShaderModule::Sprite(filter) => {
            let idx = super::host_replay::HostShaderModule::sprite_index(filter);
            host_sprite[idx].get_or_init(|| {
                let label = match filter {
                    crate::PresentationSpriteFilter::Off => "fn64-host-replay-fragment-nosprite",
                    crate::PresentationSpriteFilter::Smooth => "fn64-host-replay-fragment-smooth",
                    crate::PresentationSpriteFilter::EdgeSmooth => "fn64-host-replay-fragment-edge",
                    crate::PresentationSpriteFilter::Smart2d => "fn64-host-replay-fragment-smart2d",
                };
                device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(label),
                    source: wgpu::ShaderSource::Wgsl(compact_host_sprite_wgsl(filter).into()),
                })
            })
        }
    }
}

impl PresentationPipelines {
    pub(super) fn ensure_triangle_pipelines(&mut self, device: &wgpu::Device, multisampled: bool) {
        let target = if multisampled {
            &mut self.triangles_4x
        } else {
            &mut self.triangles_1x
        };
        if target.is_some() {
            return;
        }
        let vertex_shader = self.triangles_vertex.get_or_insert_with(|| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64-presentation-triangle-vertex"),
                source: wgpu::ShaderSource::Wgsl(
                    centroid_varyings(TRIANGLE_PIPELINE_VERTEX_WGSL).into(),
                ),
            })
        });
        let fragment_shader = self.triangles_fragment.get_or_insert_with(|| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64-presentation-triangle-fragment"),
                source: wgpu::ShaderSource::Wgsl(compact_presentation_triangle_wgsl().into()),
            })
        });
        let sample_count = if multisampled {
            PRESENTATION_SAMPLE_COUNT
        } else {
            1
        };
        *target = Some(create_triangle_pipelines(
            device,
            &self.layout,
            vertex_shader,
            fragment_shader,
            sample_count,
            PRESENTATION_STATUS_FORMAT,
        ));
    }

    pub(super) fn triangle_pipelines(&self, multisampled: bool) -> &[wgpu::RenderPipeline; 4] {
        let target = if multisampled {
            &self.triangles_4x
        } else {
            &self.triangles_1x
        };
        target
            .as_ref()
            .expect("presentation triangle pipelines ensured before render pass")
    }

    fn host_slot(multisampled: bool, with_status: bool) -> usize {
        usize::from(multisampled) * 2 + usize::from(with_status)
    }

    pub(super) fn host(&self, multisampled: bool, with_status: bool) -> &HostPipelines {
        self.host[Self::host_slot(multisampled, with_status)]
            .as_ref()
            .expect("a host replay ensures its pipelines")
    }

    fn ensure_host(&mut self, device: &wgpu::Device, multisampled: bool, with_status: bool) {
        let _ = self.host_vertex.get_or_init(|| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64-host-replay-vertex"),
                source: wgpu::ShaderSource::Wgsl(PRESENTATION_HOST_VERTEX_WGSL.into()),
            })
        });
        let slot = &mut self.host[Self::host_slot(multisampled, with_status)];
        if slot.is_none() {
            *slot = Some(HostPipelines::new(
                if multisampled {
                    PRESENTATION_SAMPLE_COUNT
                } else {
                    1
                },
                with_status.then_some(PRESENTATION_STATUS_FORMAT),
            ));
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn ensure_host_slots_for_batches(
        &mut self,
        device: &wgpu::Device,
        backend: wgpu::Backend,
        multisampled: bool,
        with_status: bool,
        fixtures: &[TriangleFixture],
        states: &[HostDrawState],
        batches: &[(usize, u32, u32)],
    ) -> Vec<usize> {
        self.ensure_host(device, multisampled, with_status);
        let host_slot = Self::host_slot(multisampled, with_status);
        let (batch_pipelines, missing_specs) = {
            let pipelines = self.host[host_slot]
                .as_mut()
                .expect("host pipelines ensured");
            pipelines.plan_batch_slots(backend, fixtures, states, batches)
        };
        if missing_specs.is_empty() {
            return batch_pipelines;
        }
        let vertex = self.host_vertex.get().expect("vertex shader ensured");
        let layout = &self.layout;
        let host_solid = &self.host_solid;
        let host_fast = &self.host_fast;
        let host_sprite = &self.host_sprite;
        let pipelines = self.host[host_slot]
            .as_ref()
            .expect("host pipelines ensured");
        let workers = parallel_compile_worker_count(backend, missing_specs.len());
        if workers <= 1 {
            for &spec in &missing_specs {
                let fragment = ensure_host_fragment_module(
                    device,
                    host_solid,
                    host_fast,
                    host_sprite,
                    spec.module_kind,
                );
                pipelines.ensure_compiled_slot(device, layout, vertex, fragment, spec);
            }
        } else {
            let next = AtomicUsize::new(0);
            let run_worker = || loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                let Some(&spec) = missing_specs.get(idx) else {
                    break;
                };
                let fragment = ensure_host_fragment_module(
                    device,
                    host_solid,
                    host_fast,
                    host_sprite,
                    spec.module_kind,
                );
                pipelines.ensure_compiled_slot(device, layout, vertex, fragment, spec);
            };
            std::thread::scope(|scope| {
                for _ in 1..workers {
                    scope.spawn(run_worker);
                }
                run_worker();
            });
        }
        batch_pipelines
    }
}

/// Replace the 11 straight-line `sprite_tap` + `sprite_key` calls in
/// `sprite_smart_2d` with a single loop hoisting tile scale/origin/bounds so
/// SPIR-V/HLSL backends do not inline 12 copies of TMEM decode + combiner
/// evaluation into every `HostShaderModule::Full` and presentation triangle
/// pipeline (which took 10–12 s per cold PSO on NVIDIA RTX 5070 Vulkan).
pub(super) fn compact_smart_2d_loop(source: String) -> String {
    const FROM: &str = r#"    let n_f = sprite_tap(e_texel + vec2<i32>(sx, 0));
    let n_h = sprite_tap(e_texel + vec2<i32>(0, sy));
    let n_i = sprite_tap(e_texel + vec2<i32>(sx, sy));
    let n_d = sprite_tap(e_texel + vec2<i32>(-sx, 0));
    let n_b = sprite_tap(e_texel + vec2<i32>(0, -sy));
    let n_c = sprite_tap(e_texel + vec2<i32>(sx, -sy));
    let n_g = sprite_tap(e_texel + vec2<i32>(-sx, sy));
    let n_f4 = sprite_tap(e_texel + vec2<i32>(2 * sx, 0));
    let n_i4 = sprite_tap(e_texel + vec2<i32>(2 * sx, sy));
    let n_h5 = sprite_tap(e_texel + vec2<i32>(0, 2 * sy));
    let n_i5 = sprite_tap(e_texel + vec2<i32>(sx, 2 * sy));

    let tap_status = sprite_status(
        sprite_status(
            sprite_status(sprite_status(e.status, n_f.status), sprite_status(n_h.status, n_i.status)),
            sprite_status(sprite_status(n_d.status, n_b.status), sprite_status(n_c.status, n_g.status)),
        ),
        sprite_status(
            sprite_status(n_f4.status, n_i4.status),
            sprite_status(n_h5.status, n_i5.status),
        ),
    );
    if tap_status != TMEM_SAMPLE_STATUS_OK {
        return TmemSampleResult(tap_status, vec4<f32>(0.0));
    }

    let cutout = sprite_cutout();
    let ke = sprite_key(e.color, cutout, shade_color);
    let kf = sprite_key(n_f.color, cutout, shade_color);
    let kh = sprite_key(n_h.color, cutout, shade_color);
    let ki = sprite_key(n_i.color, cutout, shade_color);
    let kd = sprite_key(n_d.color, cutout, shade_color);
    let kb = sprite_key(n_b.color, cutout, shade_color);
    let kc = sprite_key(n_c.color, cutout, shade_color);
    let kg = sprite_key(n_g.color, cutout, shade_color);
    let kf4 = sprite_key(n_f4.color, cutout, shade_color);
    let ki4 = sprite_key(n_i4.color, cutout, shade_color);
    let kh5 = sprite_key(n_h5.color, cutout, shade_color);
    let ki5 = sprite_key(n_i5.color, cutout, shade_color);"#;
    const TO: &str = r#"    let scale = sprite_scale();
    let centre = select(vec2<f32>(0.0), vec2<f32>(0.5), scale <= vec2<f32>(1.0));
    let origin = sprite_origin();
    let has_bounds = (fragment_combine_params.sampling_flags & 16u) != 0u;
    var min_texel = vec2<i32>(0);
    var max_texel = vec2<i32>(0);
    if has_bounds {
        let lo = vec2<i32>(floor(sprite_texel_position(fragment_combine_params.uv_bounds.xy)));
        let hi = vec2<i32>(floor(sprite_texel_position(fragment_combine_params.uv_bounds.zw)));
        min_texel = min(lo, hi);
        max_texel = max(lo, hi);
    }
    let cutout = sprite_cutout();
    let ke = sprite_key(e.color, cutout, shade_color);
    var offsets = array<vec2<i32>, 11>(
        vec2<i32>(sx, 0),
        vec2<i32>(0, sy),
        vec2<i32>(sx, sy),
        vec2<i32>(-sx, 0),
        vec2<i32>(0, -sy),
        vec2<i32>(sx, -sy),
        vec2<i32>(-sx, sy),
        vec2<i32>(2 * sx, 0),
        vec2<i32>(2 * sx, sy),
        vec2<i32>(0, 2 * sy),
        vec2<i32>(sx, 2 * sy),
    );
    var keys = array<vec4<f32>, 11>();
    var n_f = e;
    var n_h = e;
    var tap_status = e.status;
    // Uniform-guarded bound (always 11u since `sampling_flags` only uses bits
    // 0..5) keeps SPIR-V/HLSL backends from unrolling 11 full TMEM decoders.
    let tap_count = select(11u, 0u, fragment_combine_params.sampling_flags == 0xffffffffu);
    for (var idx = 0u; idx < tap_count; idx = idx + 1u) {
        var t_pos = e_texel + offsets[idx];
        if has_bounds {
            t_pos = clamp(t_pos, min_texel, max_texel);
        }
        let shifted = (vec2<f32>(t_pos) + centre) * f32(TEXEL_FRACTION_SCALE) + origin;
        let raw = vec2<i32>(ceil(shifted / scale));
        let tap = sample_committed_rgba16_point_bound(raw.x, raw.y);
        tap_status = sprite_status(tap_status, tap.status);
        if idx == 0u {
            n_f = tap;
        } else if idx == 1u {
            n_h = tap;
        }
        keys[idx] = sprite_key(tap.color, cutout, shade_color);
    }
    if tap_status != TMEM_SAMPLE_STATUS_OK {
        return TmemSampleResult(tap_status, vec4<f32>(0.0));
    }
    let kf = keys[0];
    let kh = keys[1];
    let ki = keys[2];
    let kd = keys[3];
    let kb = keys[4];
    let kc = keys[5];
    let kg = keys[6];
    let kf4 = keys[7];
    let ki4 = keys[8];
    let kh5 = keys[9];
    let ki5 = keys[10];"#;
    assert_eq!(
        source.matches(FROM).count(),
        1,
        "sprite_smart_2d neighbor gather seam must occur exactly once"
    );
    source.replacen(FROM, TO, 1)
}

pub(super) fn compact_presentation_triangle_wgsl() -> String {
    compact_smart_2d_loop(prepare_triangle_fragment_wgsl(centroid_varyings(
        &presentation_triangle_fragment_wgsl(),
    )))
}

pub(super) fn compact_host_sprite_wgsl(filter: crate::PresentationSpriteFilter) -> String {
    const SPRITE_DISPATCH_FROM: &str = r#"        } else if sprite_filter == SPRITE_FILTER_SMOOTH {
            sample = sprite_bilinear(texel, color);
        } else if sprite_filter == SPRITE_FILTER_EDGE {
            sample = sprite_edge(texel, ramp, color);
        } else if sprite_filter == SPRITE_FILTER_SMART_2D && is_rect {
            let smart_scale = sprite_scale() / f32(TEXEL_FRACTION_SCALE);
            sample = sprite_smart_2d(
                texel,
                sprite_texel_position(uv),
                raw,
                duv_dx * smart_scale,
                duv_dy * smart_scale,
                color,
            );
        } else if is_point {"#;
    let dispatch_to = match filter {
        crate::PresentationSpriteFilter::Off => "        } else if is_point {",
        crate::PresentationSpriteFilter::Smooth => {
            "        } else if sprite_filter == SPRITE_FILTER_SMOOTH {\n            sample = sprite_bilinear(texel, color);\n        } else if is_point {"
        }
        crate::PresentationSpriteFilter::EdgeSmooth => {
            "        } else if sprite_filter == SPRITE_FILTER_EDGE {\n            sample = sprite_edge(texel, ramp, color);\n        } else if is_point {"
        }
        crate::PresentationSpriteFilter::Smart2d => {
            "        } else if sprite_filter == SPRITE_FILTER_SMART_2D && is_rect {\n            let smart_scale = sprite_scale() / f32(TEXEL_FRACTION_SCALE);\n            sample = sprite_smart_2d(\n                texel,\n                sprite_texel_position(uv),\n                raw,\n                duv_dx * smart_scale,\n                duv_dy * smart_scale,\n                color,\n            );\n        } else if is_point {"
        }
    };
    let source = compact_smart_2d_loop(alpha_only_sprite_kept(host_replay_fragment_wgsl()));
    assert_eq!(
        source.matches(SPRITE_DISPATCH_FROM).count(),
        1,
        "host sprite filter dispatch seam must occur exactly once"
    );
    source.replacen(SPRITE_DISPATCH_FROM, dispatch_to, 1)
}

/// `presentation_status_reduce.wgsl` packs the failing pixel index above an
/// eight-bit status code.
const PRESENTATION_STATUS_MAX_PIXELS: u64 = 1 << 24;
const PRESENTATION_STATUS_ALL_OK: u32 = u32::MAX;

/// Interpolate the triangle varyings at a covered sample. A multisampled
/// edge pixel whose center lies outside the triangle would otherwise sample
/// TMEM at an extrapolated coordinate; fully covered pixels are unchanged.
fn centroid_varyings(source: &str) -> String {
    let mut source = source.to_owned();
    for declaration in [
        "@location(0) uv: vec2<f32>,",
        "@location(1) color: vec4<f32>,",
    ] {
        assert_eq!(
            source.matches(declaration).count(),
            1,
            "triangle varying `{declaration}` must be declared exactly once"
        );
        let location = &declaration[..12];
        source = source.replace(
            declaration,
            &format!(
                "{location} @interpolate(perspective, centroid){}",
                &declaration[12..]
            ),
        );
    }
    source
}

impl TrianglePipelineRenderer {
    pub(crate) fn begin_geometry_span(
        &mut self,
        key: ColorTargetKey,
        extent: TriangleTargetExtent,
        seed: GeometrySpanSeed<'_>,
    ) {
        let (color, depth) = match &self.retained_span_targets {
            Some(retained) if retained.extent == extent => {
                (retained.color.clone(), retained.depth.clone())
            }
            _ => {
                let color = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("fn64-geometry-span-color"),
                    size: wgpu::Extent3d {
                        width: extent.width,
                        height: extent.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: COLOR_FORMAT,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_SRC
                        | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                let color_view = color.create_view(&wgpu::TextureViewDescriptor::default());
                let depth = self.triangle_attachment(extent, DEPTH_FORMAT, false);
                self.retained_span_targets = Some(RetainedSpanTargets {
                    extent,
                    color: color.clone(),
                    color_view,
                    depth: depth.clone(),
                    seed_bind_group: None,
                    samples: None,
                });
                (color, depth)
            }
        };
        let pending_clear = match seed {
            GeometrySpanSeed::Pixels(pixels) => {
                self.gpu.queue.write_texture(
                    color.as_image_copy(),
                    pixels,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(extent.width * 4),
                        rows_per_image: Some(extent.height),
                    },
                    color.size(),
                );
                None
            }
            GeometrySpanSeed::Uniform(rgba) => {
                let [r, g, b, a] = rgba.map(|channel| f64::from(channel) / 255.0);
                Some(wgpu::Color { r, g, b, a })
            }
        };
        self.geometry_span = Some(GeometrySpanTargets {
            key,
            extent,
            color,
            depth,
            pending_clear,
            draws: 0,
            presentation: false,
            multisampled: false,
        });
    }

    pub(crate) fn suspend_replay(&mut self) -> ReplaySpan {
        ReplaySpan {
            span: self.geometry_span.take().expect("open replay"),
            retained: self
                .retained_span_targets
                .take()
                .expect("replay attachments"),
        }
    }

    pub(crate) fn resume_replay(&mut self, saved: ReplaySpan) {
        assert!(self.geometry_span.is_none());
        self.retained_span_targets = Some(saved.retained);
        self.geometry_span = Some(saved.span);
    }

    pub(crate) fn reset_geometry_span(&mut self) {
        self.geometry_span = None;
    }

    pub(crate) fn max_anisotropy(&self) -> u16 {
        self.gpu.max_anisotropy
    }

    pub(crate) fn geometry_span_key(&self) -> Option<ColorTargetKey> {
        self.geometry_span.as_ref().map(|s| s.key)
    }

    #[cfg(feature = "host-gpu-tests")]
    pub(crate) fn geometry_span_draws(&self) -> usize {
        self.geometry_span.as_ref().map_or(0, |s| s.draws)
    }

    pub(crate) fn supports_geometry_replay_extent(&self, extent: TriangleTargetExtent) -> bool {
        let limits = self.gpu.device.limits();
        let row_bytes = (u64::from(extent.width) * 4)
            .next_multiple_of(u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT));
        extent.width <= limits.max_texture_dimension_2d
            && extent.height <= limits.max_texture_dimension_2d
            && row_bytes * u64::from(extent.height) <= limits.max_buffer_size
    }

    /// Draw into the open geometry span and leave its color on the GPU.
    ///
    /// `append` encodes consumer work against the finished color in the same
    /// submission. Only four bytes return to the host: the first non-OK TMEM
    /// sample status in row-major order, exactly what a CPU scan of the full
    /// status attachment would report. The caller must not publish anything
    /// `append` produced unless `first_failure` is `None`.
    ///
    /// # Panics
    /// If no geometry span is open or `fixtures` is empty.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn draw_presentation_resident(
        &mut self,
        fixtures: &[TriangleFixture],
        append: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::Texture),
    ) -> Result<PresentationRaster, TrianglePipelineError> {
        self.draw_presentation_resident_with_policy(
            fixtures,
            crate::PresentationMsaa::X4,
            None,
            crate::PresentationFidelity::default(),
            ReadbackPolicy::SyncDiagnostic,
            append,
        )
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn draw_presentation_resident_with_msaa(
        &mut self,
        fixtures: &[TriangleFixture],
        msaa: crate::PresentationMsaa,
        append: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::Texture),
    ) -> Result<PresentationRaster, TrianglePipelineError> {
        self.draw_presentation_resident_with_policy(
            fixtures,
            msaa,
            None,
            crate::PresentationFidelity::default(),
            ReadbackPolicy::SyncDiagnostic,
            append,
        )
    }

    /// Encode a zero-readback GPU VI scanout pass reading directly from a
    /// resident GPU RGBA8 texture into `target_view` inside `encoder`.
    /// Issues 0 `device.poll(Wait)` stalls and performs 0 CPU readbacks.
    ///
    /// **Single-scanout-per-submit invariant:** callers must submit `encoder`
    /// before calling this method a second time on the same renderer.
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn encode_vi_scanout_from_texture(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        source_view: &wgpu::TextureView,
        source_dimensions: ViDimensions,
        source_format: ViPixelFormat,
        target_view: &wgpu::TextureView,
        output_dimensions: ViDimensions,
        filters: ViFilterConfig,
    ) -> Result<(), fn64_render::RenderError> {
        let device = self.gpu.device.clone();
        let device_token = self.gpu.device_token;
        let queue = self.gpu.queue.clone();
        let pass = self
            .vi_scanout_pass
            .get_or_insert_with(|| GpuViScanoutPass::new_with_token(device, device_token, queue));
        let request = ViScanoutRequest {
            source: ViScanoutSource::Gpu(GpuFramebufferHandle::from_rgba8_texture(
                source_view,
                source_dimensions,
                source_format,
            )),
            output_dimensions,
            filters,
        };
        let target = PresentTarget::GpuTexture {
            view: target_view,
            dimensions: output_dimensions,
        };
        let _ = pass.encode_into_encoder(encoder, &request, &target)?;
        Ok(())
    }

    /// Encode a zero-readback GPU VI scanout pass reading directly from a
    /// `GpuRdpRasterSession::gpu_color_cov_buffer()` into `target_view` inside
    /// `encoder`. Issues **0** `device.poll(Wait)` stalls and performs **0**
    /// CPU round-trips.
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn encode_vi_scanout_from_rdp_color_cov(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        color_cov_buffer: &wgpu::Buffer,
        target_key: crate::targets::ColorTargetKey,
        vi_origin: crate::vi_scanout::pass::ViRdramOrigin,
        source_dimensions: ViDimensions,
        source_format: ViPixelFormat,
        target_view: &wgpu::TextureView,
        output_dimensions: ViDimensions,
        filters: ViFilterConfig,
    ) -> Result<(), fn64_render::RenderError> {
        let device = self.gpu.device.clone();
        let device_token = self.gpu.device_token;
        let queue = self.gpu.queue.clone();
        let pass = self
            .vi_scanout_pass
            .get_or_insert_with(|| GpuViScanoutPass::new_with_token(device, device_token, queue));
        let handle = GpuFramebufferHandle::from_rdp_color_cov_buffer(
            color_cov_buffer,
            target_key,
            vi_origin,
            source_dimensions,
            source_format,
        )?;
        let request = ViScanoutRequest {
            source: ViScanoutSource::Gpu(handle),
            output_dimensions,
            filters,
        };
        let target = PresentTarget::GpuTexture {
            view: target_view,
            dimensions: output_dimensions,
        };
        let _ = pass.encode_into_encoder(encoder, &request, &target)?;
        Ok(())
    }

    /// Allocate a standalone fenced [`MotionScratchSpan`] completely separate
    /// from `#1235`'s `geometry_span` / `retained_span_targets`.
    pub(crate) fn create_motion_scratch_span(
        &self,
        extent: TriangleTargetExtent,
        msaa: crate::PresentationMsaa,
        byte_cost: u64,
    ) -> Result<MotionScratchSpan, TrianglePipelineError> {
        validate_triangle_extent(extent)?;
        if u64::from(extent.width) * u64::from(extent.height) >= PRESENTATION_STATUS_MAX_PIXELS {
            return Err(TrianglePipelineError::PresentationStatusTooLarge {
                width: extent.width,
                height: extent.height,
            });
        }
        let color = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64-motion-scratch-color"),
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: COLOR_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let color_view = color.create_view(&wgpu::TextureViewDescriptor::default());
        let depth = self.triangle_attachment(extent, DEPTH_FORMAT, false);
        let depth_view = depth.create_view(&wgpu::TextureViewDescriptor::default());
        let samples = if msaa == crate::PresentationMsaa::X4 {
            let make_msaa = |label, format| {
                self.gpu
                    .device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: Some(label),
                        size: wgpu::Extent3d {
                            width: extent.width,
                            height: extent.height,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: PRESENTATION_SAMPLE_COUNT,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                        view_formats: &[],
                    })
                    .create_view(&wgpu::TextureViewDescriptor::default())
            };
            Some((
                make_msaa("fn64-motion-scratch-msaa-color", COLOR_FORMAT),
                make_msaa("fn64-motion-scratch-msaa-depth", DEPTH_FORMAT),
            ))
        } else {
            None
        };
        Ok(MotionScratchSpan {
            extent,
            msaa,
            color,
            color_view,
            depth_view,
            samples,
            byte_cost,
        })
    }

    /// Resident auxiliary GPU bytes currently owned by presentation status/snapshot
    /// resources and fixture/TMEM upload pages (counted in `SharedVramBudget`).
    pub(crate) fn motion_aux_resident_bytes(&self) -> u64 {
        let resources_bytes = self.presentation_resources.as_ref().map_or(0, |r| {
            let status = u64::from(r.extent.width)
                .saturating_mul(u64::from(r.extent.height))
                .saturating_mul(u64::from(r.msaa.sample_count()));
            let bufs = r
                .snapshot
                .size()
                .saturating_add(r.first_failure.size())
                .saturating_add(r.first_failure_readback.size())
                .saturating_add((PRESENTATION_STATUS_RING_SLOTS as u64) * 4);
            status.saturating_add(bufs)
        });
        resources_bytes.saturating_add(self.fixture_upload.resident_bytes())
    }

    /// Projected auxiliary GPU bytes if `presentation_resources` is ensured for
    /// `(extent, msaa)` alongside currently resident fixture upload pages.
    pub(crate) fn projected_motion_aux_bytes(
        &self,
        extent: TriangleTargetExtent,
        msaa: crate::PresentationMsaa,
    ) -> Option<u64> {
        let resources_bytes = checked_motion_presentation_resources_aux_bytes(extent, msaa)?;
        resources_bytes.checked_add(self.fixture_upload.resident_bytes())
    }

    /// Ensure presentation pipelines and status-reduction resources exist for
    /// `motion` scratch replay WITHOUT touching `retained_span_targets` and
    /// WITHOUT ever calling `PollType::Wait` (`PresentationStatusRingBusy` if
    /// old resources still have pending async status slots).
    fn ensure_motion_presentation_resources_nonblocking(
        &mut self,
        extent: TriangleTargetExtent,
        msaa: crate::PresentationMsaa,
        padded_bytes_per_row: u32,
    ) -> Result<MotionResourcesReady, TrianglePipelineError> {
        if self.presentation_pipelines.is_none() {
            self.presentation_pipelines = Some(self.create_presentation_pipelines());
        }
        if self
            .presentation_resources
            .as_ref()
            .is_some_and(|resources| resources.extent == extent && resources.msaa == msaa)
        {
            return Ok(MotionResourcesReady::Ready(None));
        }
        let drained_failure = if let Some(old) = self.presentation_resources.as_mut() {
            let failure = old.status_ring.drain_ready(&self.gpu.device)?;
            if old.status_ring.has_pending() {
                if let Some(fail) = failure {
                    return Ok(MotionResourcesReady::DeferredFailureStop(fail));
                }
                return Err(TrianglePipelineError::PresentationStatusRingBusy);
            }
            failure
        } else {
            None
        };
        let sample_count = msaa.sample_count();
        let status_view = self
            .gpu
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("fn64-presentation-tmem-sample-status"),
                size: wgpu::Extent3d {
                    width: extent.width,
                    height: extent.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count,
                dimension: wgpu::TextureDimension::D2,
                format: PRESENTATION_STATUS_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default());
        let snapshot = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-framebuffer-color-snapshot"),
            size: u64::from(padded_bytes_per_row) * u64::from(extent.height),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let first_failure = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-first-status-failure"),
            size: 4,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let first_failure_readback = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-first-status-failure-readback"),
            size: 4,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let reduce_pipeline = if msaa == crate::PresentationMsaa::X4 {
            &self.presentation_status_reduce_pipeline
        } else {
            &self.presentation_status_reduce_1x_pipeline
        };
        let reduce_bind_group = self
            .gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("fn64-presentation-status-reduce"),
                layout: &reduce_pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&status_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: first_failure.as_entire_binding(),
                    },
                ],
            });
        let status_ring = StatusReadbackRing::new(&self.gpu.device);
        self.presentation_resources = Some(PresentationRasterResources {
            extent,
            msaa,
            status_view,
            snapshot,
            first_failure,
            first_failure_readback,
            status_ring,
            reduce_bind_group,
        });
        Ok(MotionResourcesReady::Ready(drained_failure))
    }

    /// Render a complete, fresh-cleared 120 Hz motion scratch pass into
    /// `scratch` (NEVER touching `geometry_span` or `retained_span_targets`,
    /// NEVER reusing endpoint depth/samples, and NEVER calling `PollType::Wait`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_motion_scratch_resident(
        &mut self,
        scratch: &MotionScratchSpan,
        replay: &HostReplay,
        clear_color: wgpu::Color,
        texture_pack: Option<&TexturePackControl>,
        fidelity: crate::PresentationFidelity,
        force_status_reduce: bool,
        append: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::Texture),
    ) -> Result<PresentationRaster, TrianglePipelineError> {
        if let Some(poisoned) = self.poisoned() {
            return Err(poisoned);
        }
        let extent = scratch.extent();
        let msaa = scratch.msaa();
        let want_msaa = msaa == crate::PresentationMsaa::X4;
        for fixture in &replay.fixtures {
            validate_triangle_extent(fixture.extent)?;
            if fixture.extent != extent {
                return Err(TrianglePipelineError::MixedExtent {
                    first: extent,
                    other: fixture.extent,
                });
            }
        }
        let padded_bytes_per_row =
            (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let drained_on_realloc = match self.ensure_motion_presentation_resources_nonblocking(
            extent,
            msaa,
            padded_bytes_per_row,
        )? {
            MotionResourcesReady::Ready(drained) => drained,
            MotionResourcesReady::DeferredFailureStop(fail) => {
                // Old resources still have pending async status slots with a
                // different `(extent, msaa)` — report the deferred failure
                // immediately without binding the mismatched `status_view`.
                return Ok(PresentationRaster {
                    color: scratch.color.clone(),
                    status: PresentationStatusCheck::Checked(Some(fail)),
                });
            }
        };
        let run_status_reduce = force_status_reduce || replay.needs_status_check();

        // Reserve nonblocking status slot BEFORE encoding or submitting so a
        // saturated ring refuses immediately with zero `PollType::Wait` and zero
        // wasted GPU work.
        let (reserved_slot, deferred_failure) = if run_status_reduce {
            let attempt = self
                .presentation_resources
                .as_mut()
                .expect("presentation resources were just ensured")
                .status_ring
                .try_acquire_slot_nonblocking(&self.gpu.device)?;
            match attempt {
                NonblockingStatusSlot::Acquired {
                    slot_idx,
                    buffer,
                    deferred_failure,
                } => (Some((slot_idx, buffer)), drained_on_realloc.or(deferred_failure)),
                NonblockingStatusSlot::Busy { deferred_failure } => {
                    if let Some(fail) = drained_on_realloc.or(deferred_failure) {
                        return Ok(PresentationRaster {
                            color: scratch.color.clone(),
                            status: PresentationStatusCheck::Checked(Some(fail)),
                        });
                    }
                    return Err(TrianglePipelineError::PresentationStatusRingBusy);
                }
            }
        } else {
            let deferred = self
                .presentation_resources
                .as_mut()
                .expect("presentation resources were just ensured")
                .status_ring
                .drain_ready(&self.gpu.device)?;
            (None, drained_on_realloc.or(deferred))
        };

        let layout = FixtureLayout::new(&self.gpu.device.limits());
        if !replay.fixtures.is_empty() {
            self.fixture_upload.upload_host_batched(
                &layout,
                &self.gpu,
                &replay.fixtures,
                &replay.states,
                padded_bytes_per_row / 4,
            );
        } else {
            self.fixture_upload.clear_host_batches();
        }
        self.presentation_pipelines
            .as_mut()
            .expect("presentation pipelines were just ensured")
            .ensure_host(&self.gpu.device, want_msaa, run_status_reduce);

        enum OwnedHdGroups {
            Shared(wgpu::BindGroup),
            PerDraw(Vec<wgpu::BindGroup>),
        }
        let owned_hd_groups = {
            let max_aniso = self.gpu.max_anisotropy;
            let hd_cache = &mut self
                .presentation_pipelines
                .as_mut()
                .expect("presentation pipelines were just ensured")
                .hd_textures;
            if texture_pack.is_none_or(|pack| !pack.has_active_work()) {
                OwnedHdGroups::Shared(hd_cache.default_bind_group.clone())
            } else {
                OwnedHdGroups::PerDraw(
                    self.fixture_upload
                        .host_batches()
                        .iter()
                        .enumerate()
                        .map(|(batch_idx, &(rep_idx, _, _))| {
                            let pool_key = self.fixture_upload.entry_key(batch_idx);
                            hd_cache.resolve_for_draw(
                                &self.gpu.device,
                                &self.gpu.queue,
                                texture_pack,
                                pool_key,
                                &replay.fixtures[rep_idx],
                                fidelity,
                                max_aniso,
                            )
                        })
                        .collect(),
                )
            }
        };
        let hd_bind_groups = match &owned_hd_groups {
            OwnedHdGroups::Shared(shared) => HdBindGroups::Shared(shared),
            OwnedHdGroups::PerDraw(list) => HdBindGroups::PerDraw(list),
        };
        let resources = self
            .presentation_resources
            .as_ref()
            .expect("presentation resources were just ensured");
        let (status_view, snapshot, first_failure, reduce_bind_group) = (
            resources.status_view.clone(),
            resources.snapshot.clone(),
            resources.first_failure.clone(),
            resources.reduce_bind_group.clone(),
        );
        if run_status_reduce {
            self.gpu
                .queue
                .write_buffer(&first_failure, 0, &PRESENTATION_STATUS_ALL_OK.to_le_bytes());
        }
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-motion-scratch-raster"),
            });

        // Always start from fresh clear color AND fresh clear depth (1.0).
        if replay.states.is_empty() {
            let (color_view, resolve_view, depth_view) = match &scratch.samples {
                Some((msaa_c, msaa_d)) => (msaa_c, Some(&scratch.color_view), msaa_d),
                None => (&scratch.color_view, None, &scratch.depth_view),
            };
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("fn64-motion-scratch-clear-only"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color_view,
                    resolve_target: resolve_view,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear_color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        } else {
            let (color_view, resolve_view, depth_view, pipeline_kind) = match &scratch.samples {
                Some((msaa_c, msaa_d)) => (
                    msaa_c,
                    Some(&scratch.color_view),
                    msaa_d,
                    FixturePipelineKind::Presentation4x,
                ),
                None => (
                    &scratch.color_view,
                    None,
                    &scratch.depth_view,
                    FixturePipelineKind::Presentation1x,
                ),
            };
            let targets = FixtureRunTargets {
                color_texture: &scratch.color,
                color_view,
                resolve_view,
                depth_view,
                status_view: &status_view,
                pipeline_kind,
                hd_bind_groups: Some(hd_bind_groups),
                snapshot: Some(&snapshot),
                padded_bytes_per_row,
                clear_color: true,
                clear_depth: true,
            };
            self.encode_host_replay(
                &mut encoder,
                &replay.fixtures,
                &replay.states,
                &layout,
                targets,
                Some(clear_color),
                run_status_reduce,
            );
        }

        if run_status_reduce {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fn64-motion-scratch-status-reduce"),
                timestamp_writes: None,
            });
            pass.set_pipeline(if want_msaa {
                &self.presentation_status_reduce_pipeline
            } else {
                &self.presentation_status_reduce_1x_pipeline
            });
            pass.set_bind_group(0, &reduce_bind_group, &[]);
            pass.dispatch_workgroups(extent.width.div_ceil(8), extent.height.div_ceil(8), 1);
            drop(pass);
            if let Some((_, ref slot_buf)) = reserved_slot {
                encoder.copy_buffer_to_buffer(&first_failure, 0, slot_buf, 0, 4);
            }
        }

        append(&mut encoder, &scratch.color);
        self.gpu.queue.submit([encoder.finish()]);

        if let Some((slot_idx, _)) = reserved_slot {
            self.presentation_resources
                .as_mut()
                .expect("presentation resources exist")
                .status_ring
                .arm_pending(slot_idx);
        }
        // Non-blocking poll only — ZERO `PollType::Wait`.
        let _ = self.gpu.device.poll(wgpu::PollType::Poll);
        if let Some(poisoned) = self.poisoned() {
            return Err(poisoned);
        }
        Ok(PresentationRaster {
            color: scratch.color.clone(),
            status: PresentationStatusCheck::Checked(deferred_failure),
        })
    }

    /// Test-only seam: saturate all status readback ring slots with unresolved
    /// channels so host-GPU tests can prove nonblocking `PresentationStatusRingBusy`
    /// refusal with zero `PollType::Wait`.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn saturate_status_ring_for_test(
        &mut self,
        extent: TriangleTargetExtent,
        msaa: crate::PresentationMsaa,
    ) -> Vec<mpsc::SyncSender<Result<(), wgpu::BufferAsyncError>>> {
        self.saturate_status_ring_leaving_free_for_test(extent, msaa, 0)
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn saturate_status_ring_leaving_free_for_test(
        &mut self,
        extent: TriangleTargetExtent,
        msaa: crate::PresentationMsaa,
        leave_free: usize,
    ) -> Vec<mpsc::SyncSender<Result<(), wgpu::BufferAsyncError>>> {
        let padded = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let _ = self.ensure_motion_presentation_resources_nonblocking(extent, msaa, padded);
        self.presentation_resources
            .as_mut()
            .expect("presentation resources exist")
            .status_ring
            .saturate_slots_leaving_free_for_test(leave_free)
    }

    /// Raster a target history or its appended operations at host resolution.
    pub(crate) fn draw_host_replay_resident(
        &mut self,
        replay: &HostReplay,
        msaa: crate::PresentationMsaa,
        texture_pack: Option<&TexturePackControl>,
        fidelity: crate::PresentationFidelity,
        append: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::Texture),
    ) -> Result<PresentationRaster, TrianglePipelineError> {
        // When no draw uses dynamic LOD tiles, `fs_host` cannot fail TMEM
        // status, so the status-reduce compute pass is skipped and
        // `AsyncDeferred` submits raster + compose with zero GPU-CPU wait
        // stalls. When a draw uses `LOD_TILES`, read status synchronously via
        // `SyncDiagnostic` so an unbound mip tile refuses frame N before
        // publication or `CachedRaster` caching rather than publishing an
        // opaque-black raster and failing frame N+1.
        let needs_status_check = replay.needs_status_check();
        let readback_policy = if needs_status_check {
            ReadbackPolicy::SyncDiagnostic
        } else {
            ReadbackPolicy::AsyncDeferred
        };
        self.draw_presentation(
            &replay.fixtures,
            Some(&replay.states),
            needs_status_check,
            msaa,
            texture_pack,
            fidelity,
            readback_policy,
            append,
        )
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn draw_presentation_resident_with_policy(
        &mut self,
        fixtures: &[TriangleFixture],
        msaa: crate::PresentationMsaa,
        texture_pack: Option<&TexturePackControl>,
        fidelity: crate::PresentationFidelity,
        readback_policy: ReadbackPolicy,
        append: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::Texture),
    ) -> Result<PresentationRaster, TrianglePipelineError> {
        self.draw_presentation(
            fixtures,
            None,
            true,
            msaa,
            texture_pack,
            fidelity,
            readback_policy,
            append,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_presentation(
        &mut self,
        fixtures: &[TriangleFixture],
        host: Option<&[HostDrawState]>,
        run_status_reduce: bool,
        msaa: crate::PresentationMsaa,
        texture_pack: Option<&TexturePackControl>,
        fidelity: crate::PresentationFidelity,
        readback_policy: ReadbackPolicy,
        append: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::Texture),
    ) -> Result<PresentationRaster, TrianglePipelineError> {
        assert!(
            !fixtures.is_empty(),
            "draw_presentation_resident requires at least one fixture"
        );
        if let Some(poisoned) = self.poisoned() {
            return Err(poisoned);
        }
        let span = self
            .geometry_span
            .as_ref()
            .expect("presentation raster requires an open geometry span");
        let (extent, color_texture, span_depth_texture, retained_depth, span_presentation, seeded) = (
            span.extent,
            span.color.clone(),
            span.depth.clone(),
            span.draws > 0,
            span.presentation,
            span.multisampled,
        );
        let want_msaa = msaa == crate::PresentationMsaa::X4;
        assert!(
            !retained_depth || span_presentation,
            "presentation draws cannot follow exact single-sample draws in one geometry span"
        );
        assert!(
            !retained_depth || seeded == want_msaa,
            "cannot mix 1x and 4x MSAA presentation draws in one geometry span"
        );
        for fixture in fixtures {
            validate_triangle_extent(fixture.extent)?;
            if fixture.extent != extent {
                return Err(TrianglePipelineError::MixedExtent {
                    first: extent,
                    other: fixture.extent,
                });
            }
        }
        if u64::from(extent.width) * u64::from(extent.height) >= PRESENTATION_STATUS_MAX_PIXELS {
            return Err(TrianglePipelineError::PresentationStatusTooLarge {
                width: extent.width,
                height: extent.height,
            });
        }
        let padded_bytes_per_row =
            (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let layout = FixtureLayout::new(&self.gpu.device.limits());
        if let Some(states) = host {
            self.fixture_upload.upload_host_batched(
                &layout,
                &self.gpu,
                fixtures,
                states,
                padded_bytes_per_row / 4,
            );
        } else {
            self.fixture_upload.upload(
                &layout,
                &self.gpu,
                fixtures,
                None,
                padded_bytes_per_row / 4,
                true,
            );
        }
        let drained_on_realloc =
            self.ensure_presentation_resources(extent, msaa, padded_bytes_per_row)?;
        if host.is_some() {
            self.presentation_pipelines
                .as_mut()
                .expect("presentation pipelines were just ensured")
                .ensure_host(&self.gpu.device, want_msaa, run_status_reduce);
        }
        enum OwnedHdGroups {
            Shared(wgpu::BindGroup),
            PerDraw(Vec<wgpu::BindGroup>),
        }
        let owned_hd_groups = {
            let max_aniso = self.gpu.max_anisotropy;
            let hd_cache = &mut self
                .presentation_pipelines
                .as_mut()
                .expect("presentation pipelines were just ensured")
                .hd_textures;
            if texture_pack.is_none_or(|pack| !pack.has_active_work()) {
                OwnedHdGroups::Shared(hd_cache.default_bind_group.clone())
            } else if host.is_some() {
                OwnedHdGroups::PerDraw(
                    self.fixture_upload
                        .host_batches()
                        .iter()
                        .enumerate()
                        .map(|(batch_idx, &(rep_idx, _, _))| {
                            let pool_key = self.fixture_upload.entry_key(batch_idx);
                            hd_cache.resolve_for_draw(
                                &self.gpu.device,
                                &self.gpu.queue,
                                texture_pack,
                                pool_key,
                                &fixtures[rep_idx],
                                fidelity,
                                max_aniso,
                            )
                        })
                        .collect(),
                )
            } else {
                OwnedHdGroups::PerDraw(
                    fixtures
                        .iter()
                        .enumerate()
                        .map(|(index, fixture)| {
                            let pool_key = self.fixture_upload.entry_key(index);
                            hd_cache.resolve_for_draw(
                                &self.gpu.device,
                                &self.gpu.queue,
                                texture_pack,
                                pool_key,
                                fixture,
                                fidelity,
                                max_aniso,
                            )
                        })
                        .collect(),
                )
            }
        };
        let hd_bind_groups = match &owned_hd_groups {
            OwnedHdGroups::Shared(shared) => HdBindGroups::Shared(shared),
            OwnedHdGroups::PerDraw(list) => HdBindGroups::PerDraw(list),
        };
        let resources = self
            .presentation_resources
            .as_ref()
            .expect("presentation resources were just ensured");
        let (status_view, snapshot, first_failure, first_failure_readback, reduce_bind_group) = (
            resources.status_view.clone(),
            resources.snapshot.clone(),
            resources.first_failure.clone(),
            resources.first_failure_readback.clone(),
            resources.reduce_bind_group.clone(),
        );
        let color_view = self
            .retained_span_targets
            .as_ref()
            .filter(|retained| retained.extent == extent)
            .map(|retained| retained.color_view.clone())
            .unwrap_or_else(|| color_texture.create_view(&wgpu::TextureViewDescriptor::default()));
        let span_depth_view =
            span_depth_texture.create_view(&wgpu::TextureViewDescriptor::default());
        if run_status_reduce {
            self.gpu
                .queue
                .write_buffer(&first_failure, 0, &PRESENTATION_STATUS_ALL_OK.to_le_bytes());
        }
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-presentation-raster"),
            });
        // For host replay with a uniform seed clear, fold the clear directly
        // into the single host-replay render pass instead of opening a separate
        // MSAA seed-clear pass and round-tripping the 4x attachment through RAM.
        let folded_host_clear = if host.is_some() && !seeded {
            self.geometry_span
                .as_mut()
                .and_then(|span| span.pending_clear.take())
        } else {
            None
        };
        if want_msaa {
            let (color, depth) = self
                .retained_span_targets
                .as_ref()
                .and_then(|targets| targets.samples.clone())
                .expect("4x replay attachments");
            let (msaa_color, msaa_depth) = (&color, &depth);
            if !seeded && folded_host_clear.is_none() {
                self.encode_presentation_seed(&mut encoder, &color_view, msaa_color);
            }
            let targets = FixtureRunTargets {
                color_texture: &color_texture,
                color_view: msaa_color,
                resolve_view: Some(&color_view),
                depth_view: msaa_depth,
                status_view: &status_view,
                pipeline_kind: FixturePipelineKind::Presentation4x,
                hd_bind_groups: Some(hd_bind_groups),
                snapshot: Some(&snapshot),
                padded_bytes_per_row,
                clear_color: false,
                clear_depth: !retained_depth,
            };
            self.encode_presentation_draws(
                &mut encoder,
                fixtures,
                host,
                &layout,
                targets,
                folded_host_clear,
                run_status_reduce,
            );
        } else {
            if folded_host_clear.is_none() {
                self.encode_pending_span_clear(&mut encoder, &color_view);
            }
            let targets = FixtureRunTargets {
                color_texture: &color_texture,
                color_view: &color_view,
                resolve_view: None,
                depth_view: &span_depth_view,
                status_view: &status_view,
                pipeline_kind: FixturePipelineKind::Presentation1x,
                hd_bind_groups: Some(hd_bind_groups),
                snapshot: Some(&snapshot),
                padded_bytes_per_row,
                clear_color: false,
                clear_depth: !retained_depth,
            };
            self.encode_presentation_draws(
                &mut encoder,
                fixtures,
                host,
                &layout,
                targets,
                folded_host_clear,
                run_status_reduce,
            );
        }
        if run_status_reduce {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fn64-presentation-status-reduce"),
                timestamp_writes: None,
            });
            pass.set_pipeline(if want_msaa {
                &self.presentation_status_reduce_pipeline
            } else {
                &self.presentation_status_reduce_1x_pipeline
            });
            pass.set_bind_group(0, &reduce_bind_group, &[]);
            pass.dispatch_workgroups(extent.width.div_ceil(8), extent.height.div_ceil(8), 1);
        }
        let poll_timeout = self.gpu.poll_timeout();
        let async_slot = match readback_policy {
            ReadbackPolicy::AsyncDeferred if run_status_reduce => {
                let acquired = self
                    .presentation_resources
                    .as_mut()
                    .expect("presentation resources were just ensured")
                    .status_ring
                    .acquire_slot(&self.gpu.device, poll_timeout, &mut self.sync_wait_count);
                let (slot_idx, slot_buf, deferred_failure) = match acquired {
                    Ok(ok) => ok,
                    Err(err) => {
                        self.presentation_resources = None;
                        return Err(err);
                    }
                };
                encoder.copy_buffer_to_buffer(&first_failure, 0, &slot_buf, 0, 4);
                Some((Some(slot_idx), drained_on_realloc.or(deferred_failure)))
            }
            ReadbackPolicy::AsyncDeferred => {
                let deferred_failure = match self
                    .presentation_resources
                    .as_mut()
                    .expect("presentation resources were just ensured")
                    .status_ring
                    .drain_ready(&self.gpu.device)
                {
                    Ok(failure) => failure,
                    Err(err) => {
                        self.presentation_resources = None;
                        return Err(err);
                    }
                };
                Some((None, drained_on_realloc.or(deferred_failure)))
            }
            ReadbackPolicy::SyncDiagnostic if run_status_reduce => {
                encoder.copy_buffer_to_buffer(&first_failure, 0, &first_failure_readback, 0, 4);
                None
            }
            ReadbackPolicy::SyncDiagnostic | ReadbackPolicy::ZeroReadback => None,
        };
        append(&mut encoder, &color_texture);
        self.gpu.queue.submit([encoder.finish()]);
        if let Some(span) = &mut self.geometry_span {
            span.draws += fixtures.len();
            span.presentation = true;
            span.multisampled = want_msaa;
        }
        let status = match readback_policy {
            ReadbackPolicy::ZeroReadback => match drained_on_realloc {
                Some(failure) => PresentationStatusCheck::Checked(Some(failure)),
                None => PresentationStatusCheck::Unchecked,
            },
            ReadbackPolicy::AsyncDeferred => {
                let (slot_idx, deferred_failure) =
                    async_slot.expect("AsyncDeferred evaluated deferred status");
                if let Some(slot_idx) = slot_idx {
                    self.presentation_resources
                        .as_mut()
                        .expect("presentation resources exist")
                        .status_ring
                        .arm_pending(slot_idx);
                }
                // Non-blocking poll lets the GPU start work without stalling.
                let _ = self.gpu.device.poll(wgpu::PollType::Poll);
                PresentationStatusCheck::Checked(deferred_failure)
            }
            ReadbackPolicy::SyncDiagnostic if run_status_reduce => {
                self.sync_wait_count += 1;
                let packed = match map_and_read(&self.gpu.device, &first_failure_readback, poll_timeout) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        first_failure_readback.unmap();
                        self.presentation_resources = None;
                        return Err(err);
                    }
                };
                let packed =
                    u32::from_le_bytes(packed[..4].try_into().expect("four status bytes"));
                let sync_failure =
                    (packed != PRESENTATION_STATUS_ALL_OK).then(|| PresentationStatusFailure {
                        pixel: (packed >> 8) as usize,
                        status: packed & 0xff,
                    });
                PresentationStatusCheck::Checked(drained_on_realloc.or(sync_failure))
            }
            ReadbackPolicy::SyncDiagnostic => PresentationStatusCheck::Checked(drained_on_realloc),
        };
        if let Some(poisoned) = self.poisoned() {
            return Err(poisoned);
        }
        Ok(PresentationRaster {
            color: color_texture,
            status,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_presentation_draws(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        fixtures: &[TriangleFixture],
        host: Option<&[HostDrawState]>,
        layout: &FixtureLayout,
        targets: FixtureRunTargets<'_>,
        clear_color: Option<wgpu::Color>,
        store_status: bool,
    ) {
        match host {
            Some(states) => self.encode_host_replay(
                encoder,
                fixtures,
                states,
                layout,
                targets,
                clear_color,
                store_status,
            ),
            None => {
                self.encode_fixture_runs(encoder, fixtures, layout, targets);
            }
        }
    }

    fn create_presentation_pipelines(&self) -> PresentationPipelines {
        let hd_textures = HdTextureGpuCache::new(&self.gpu.device, &self.gpu.queue);
        let presentation_pipeline_layout =
            self.gpu
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("fn64-presentation-triangle-pipeline-layout"),
                    bind_group_layouts: &[
                        Some(&self.bind_group_layout),
                        Some(&hd_textures.bind_group_layout),
                    ],
                    immediate_size: 0,
                });
        let seed_shader = self
            .gpu
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64-presentation-multisample-seed"),
                source: wgpu::ShaderSource::Wgsl(PRESENTATION_MSAA_SEED_WGSL.into()),
            });
        let seed = self
            .gpu
            .device
            .recorded_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("fn64-presentation-multisample-seed"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &seed_shader,
                    entry_point: Some("seed_vertex"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState {
                    count: PRESENTATION_SAMPLE_COUNT,
                    ..wgpu::MultisampleState::default()
                },
                fragment: Some(wgpu::FragmentState {
                    module: &seed_shader,
                    entry_point: Some("seed_fragment"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: COLOR_FORMAT,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            });
        PresentationPipelines {
            triangles_vertex: None,
            triangles_fragment: None,
            triangles_4x: None,
            triangles_1x: None,
            hd_textures,
            seed,
            layout: presentation_pipeline_layout,
            host_vertex: OnceLock::new(),
            host_solid: OnceLock::new(),
            host_fast: OnceLock::new(),
            host_sprite: std::array::from_fn(|_| OnceLock::new()),
            host: [None, None, None, None],
        }
    }

    /// Replicate the span's single-sample seed into every multisample before
    /// its first presentation draw. A uniform seed clears and resolves.
    fn encode_presentation_seed(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        color_view: &wgpu::TextureView,
        multisample_view: &wgpu::TextureView,
    ) {
        if let Some(clear) = self
            .geometry_span
            .as_mut()
            .and_then(|span| span.pending_clear.take())
        {
            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("fn64-presentation-seed-clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: multisample_view,
                    resolve_target: Some(color_view),
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            return;
        }
        let seed = &self
            .presentation_pipelines
            .as_ref()
            .expect("presentation pipelines precede their seed")
            .seed;
        let bind_group = if let Some(retained) = self.retained_span_targets.as_mut() {
            let retained_view = &retained.color_view;
            retained
                .seed_bind_group
                .get_or_insert_with(|| {
                    self.gpu
                        .device
                        .create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("fn64-presentation-multisample-seed"),
                            layout: &seed.get_bind_group_layout(0),
                            entries: &[wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(retained_view),
                            }],
                        })
                })
                .clone()
        } else {
            self.gpu
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("fn64-presentation-multisample-seed"),
                    layout: &seed.get_bind_group_layout(0),
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(color_view),
                    }],
                })
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fn64-presentation-multisample-seed"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: multisample_view,
                resolve_target: None,
                depth_slice: None,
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
        pass.set_pipeline(seed);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
    }

    fn ensure_presentation_resources(
        &mut self,
        extent: TriangleTargetExtent,
        msaa: crate::PresentationMsaa,
        padded_bytes_per_row: u32,
    ) -> Result<Option<PresentationStatusFailure>, TrianglePipelineError> {
        if self.presentation_pipelines.is_none() {
            self.presentation_pipelines = Some(self.create_presentation_pipelines());
        }
        let sample_count = msaa.sample_count();
        let make_attachment = |label, format, usage| {
            self.gpu
                .device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: extent.width,
                        height: extent.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | usage,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        let retained = self
            .retained_span_targets
            .as_mut()
            .expect("open geometry span");
        if msaa == crate::PresentationMsaa::X4 {
            retained.samples.get_or_insert_with(|| {
                (
                    make_attachment(
                        "fn64-presentation-multisample-color",
                        COLOR_FORMAT,
                        wgpu::TextureUsages::empty(),
                    ),
                    make_attachment(
                        "fn64-presentation-multisample-depth",
                        DEPTH_FORMAT,
                        wgpu::TextureUsages::empty(),
                    ),
                )
            });
        } else {
            retained.samples = None;
        }
        if self
            .presentation_resources
            .as_ref()
            .is_some_and(|resources| resources.extent == extent && resources.msaa == msaa)
        {
            return Ok(None);
        }
        // Drain any pending async status ring slots before replacing resources
        // and propagate any observed failure so an extent or MSAA change never
        // discards in-flight failure statuses.
        let drained_failure = if let Some(old) = self.presentation_resources.as_mut() {
            let poll_timeout = self.gpu.poll_timeout();
            match old.status_ring.drain_all_blocking(
                &self.gpu.device,
                poll_timeout,
                &mut self.sync_wait_count,
            ) {
                Ok(failure) => failure,
                Err(err) => {
                    self.presentation_resources = None;
                    return Err(err);
                }
            }
        } else {
            None
        };
        let status_view = make_attachment(
            "fn64-presentation-tmem-sample-status",
            PRESENTATION_STATUS_FORMAT,
            wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let snapshot = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-framebuffer-color-snapshot"),
            size: u64::from(padded_bytes_per_row) * u64::from(extent.height),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let first_failure = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-first-status-failure"),
            size: 4,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let first_failure_readback = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-first-status-failure-readback"),
            size: 4,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let reduce_pipeline = if msaa == crate::PresentationMsaa::X4 {
            &self.presentation_status_reduce_pipeline
        } else {
            &self.presentation_status_reduce_1x_pipeline
        };
        let reduce_bind_group = self
            .gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("fn64-presentation-status-reduce"),
                layout: &reduce_pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&status_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: first_failure.as_entire_binding(),
                    },
                ],
            });
        let status_ring = StatusReadbackRing::new(&self.gpu.device);
        self.presentation_resources = Some(PresentationRasterResources {
            extent,
            msaa,
            status_view,
            snapshot,
            first_failure,
            first_failure_readback,
            status_ring,
            reduce_bind_group,
        });
        Ok(drained_failure)
    }
}

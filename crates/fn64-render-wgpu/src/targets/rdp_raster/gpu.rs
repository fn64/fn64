//! GPU-resident `wgpu` Compute RDP Tile Rasterizer & Lazy RDRAM Readback.
//!
//! Implements [`RdpRasterBackend`] over device-resident `u32`-packed
//! color+coverage storage buffers (`color_cov_buf`) and depth storage buffers
//! (`depth_buf`):
//! - `Rgba16` (`pixels` words): bits `[0..16)` = native 16-bit RGBA5551 pixel,
//!   bits `[16..20)` = exact 3-bit coverage count (`1..=8`).
//! - `Rgba32` (`2 * pixels` words): `[0..pixels)` = big-endian 32-bit
//!   `R<<24 | G<<16 | B<<8 | A`, `[pixels..2*pixels)` = exact coverage (`1..=8`).
//! - `depth_buf` (`pixels` words): bits `[0..18)` = 18-bit working Z,
//!   bits `[18..22)` = 4-bit encoded DeltaZ exponent,
//!   bits `[22..24)` = `DepthCellSource`.
//!
//! `submit_batch` encodes all `FillRectangle`, `TextureRectangle`, and
//! `RawTriangle` ops in one `CommandEncoder` and one `ComputePass` using
//! dynamic uniform offsets (zero per-frame bind-group allocations, zero
//! shared-uniform hazards) and submits with **0** `device.poll(Wait)` stalls.
//! Each surface owns its own sticky `status_buf` so TMEM or depth errors can
//! never be overwritten by a subsequent clean batch or bleed across surfaces.
//! Host RDRAM bytes and depth cells are only read back lazily when
//! [`RdpRasterBackend::readback_surface`] is called with a valid
//! [`ReadbackFence`], and are cached per `(SurfaceId, SurfaceGeneration)`.

use crate::pipeline_timing::PipelineDevice;
use std::collections::HashMap;
use std::sync::mpsc;
use std::time::Duration;

use crate::blend::PreparedBlendPlan;
use crate::coverage::Coverage;
use crate::raw_dpc::triangle_span;
use crate::shader_manifest::rdp_tile_raster_wgsl;
use crate::state::{AlphaCompare, AlphaDither, CycleType, DepthMode as StateDepthMode};
use crate::targets::raw_triangle::{DepthCell, DepthCellSource};
use crate::targets::texrect::{clip_texrect_extent_for_cycle, TexrectLodFraction};
use crate::targets::{ColorCoverageState, ColorTargetFormat, ColorTargetKey};
use crate::tmem::{
    TileBindingParams, TILE_BINDING_PARAMS_BYTES, TMEM_BYTE_WORDS, TMEM_VALIDITY_WORDS,
};
use crate::{ImageFormat, PixelSize, TextureFilter, TextureLutMode};

use super::{
    materialize_depth_seed, validate_seed_bytes_and_coverage, BackendInstanceId,
    BatchSubmitFences, ColorDepthSurfaceHandle, CoverageDestination, CoverageToggle, DepthSeed,
    DepthSource, DepthToggle, RdpBatchDepthAttachment, RdpDrawBatch, RdpDrawCommand,
    RdpFillRectOp, RdpRasterBackend, RdpRasterError, RdpRawTriangleOp, RdpTexRectOp,
    ReadbackFence, SurfaceGeneration, SurfaceId, SurfaceReadback, SurfaceResidency, SurfaceSeed,
    TexturePerspective, TmemSnapshotId, ZBufferHandle, ZBufferId, ZBufferKey, ZBufferReadback,
    ZBufferReadbackFence,
};

const READBACK_TIMEOUT: Duration = Duration::from_secs(5);
const FILL_OP_BYTES: usize = 32; // 8 x u32
const TEXRECT_OP_BYTES: usize = 128; // 32 x u32/f32
const TRI_OP_BYTES: usize = 256; // 64 x u32/i32/f32
const STATUS_ALL_OK: u32 = u32::MAX;

pub(super) const TEXRECT_FLAG_FLIPPED: u32 = 1 << 0;
pub(super) const TEXRECT_FLAG_BILERP: u32 = 1 << 1;
pub(super) const TEXRECT_FLAG_CYCLE_SHIFT: u32 = 2;
pub(super) const TEXRECT_FLAG_ALPHA_COMPARE_THRESHOLD: u32 = 1 << 4;
pub(super) const TEXRECT_FLAG_ALPHA_CVG_SEL: u32 = 1 << 5;
pub(super) const TEXRECT_FLAG_CVG_X_ALPHA: u32 = 1 << 6;
pub(super) const TEXRECT_FLAG_CVG_DST_SHIFT: u32 = 7;
pub(super) const TEXRECT_FLAG_IMAGE_READ_EN: u32 = 1 << 9;
pub(super) const TEXRECT_FLAG_FORCE_BLEND: u32 = 1 << 10;
pub(super) const TEXRECT_FLAG_AA_EN: u32 = 1 << 11;
pub(super) const TEXRECT_FLAG_COLOR_ON_CVG: u32 = 1 << 12;
pub(super) const TEXRECT_FLAG_COPY_RGBA16_ALPHA_BIT: u32 = 1 << 13;
pub(super) const FLAG_RGB_DITHER_SHIFT: u32 = 22;

pub(super) const TRI_FLAG_LEFT_MAJOR: u32 = 1 << 0;
pub(super) const TRI_FLAG_BILERP: u32 = 1 << 1;
pub(super) const TRI_FLAG_CYCLE_SHIFT: u32 = 2;
pub(super) const TRI_FLAG_ALPHA_COMPARE_THRESHOLD: u32 = 1 << 4;
pub(super) const TRI_FLAG_ALPHA_CVG_SEL: u32 = 1 << 5;
pub(super) const TRI_FLAG_CVG_X_ALPHA: u32 = 1 << 6;
pub(super) const TRI_FLAG_CVG_DST_SHIFT: u32 = 7;
pub(super) const TRI_FLAG_IMAGE_READ_EN: u32 = 1 << 9;
pub(super) const TRI_FLAG_FORCE_BLEND: u32 = 1 << 10;
pub(super) const TRI_FLAG_AA_EN: u32 = 1 << 11;
pub(super) const TRI_FLAG_COLOR_ON_CVG: u32 = 1 << 12;
pub(super) const TRI_FLAG_HAS_SHADE: u32 = 1 << 13;
pub(super) const TRI_FLAG_HAS_TEX: u32 = 1 << 14;
pub(super) const TRI_FLAG_PERSPECTIVE: u32 = 1 << 15;
pub(super) const TRI_FLAG_Z_CMP: u32 = 1 << 16;
pub(super) const TRI_FLAG_Z_UPD: u32 = 1 << 17;
pub(super) const TRI_FLAG_Z_SRC_PRIM: u32 = 1 << 18;
pub(super) const TRI_FLAG_Z_MODE_SHIFT: u32 = 19;

struct GpuResidentSurface {
    key: ColorTargetKey,
    generation: SurfaceGeneration,
    color_cov_buf: wgpu::Buffer,
    status_buf: wgpu::Buffer,
    status_staging: Option<wgpu::Buffer>,
    staging_buf: Option<wgpu::Buffer>,
    cached_raster_bg: Option<(u64, Option<ZBufferId>, wgpu::BindGroup)>,
    cached_readback: Option<SurfaceReadback>,
}

struct GpuResidentZBuffer {
    key: ZBufferKey,
    generation: SurfaceGeneration,
    depth_buf: wgpu::Buffer,
    depth_staging: Option<wgpu::Buffer>,
    cached_readback: Option<ZBufferReadback>,
}

struct BatchBuffers {
    ops_bytes_cap: usize,
    tmem_cap: usize,
    dispatch_cap: usize,
    ops_buf: wgpu::Buffer,
    tmem_bytes_buf: wgpu::Buffer,
    tmem_validity_buf: wgpu::Buffer,
    tile_buf: wgpu::Buffer,
    tmem_bg: wgpu::BindGroup,
    dispatch_buf: wgpu::Buffer,
    dispatch_bg: wgpu::BindGroup,
    dispatch_stride: u32,
}

/// Format codes in rdp_tile_raster.wgsl.
#[derive(Clone, Copy)]
#[repr(u32)]
enum GpuColorFormat {
    Rgba16 = 0,
    Rgba32 = 1,
}

impl TryFrom<ColorTargetFormat> for GpuColorFormat {
    type Error = RdpRasterError;

    fn try_from(format: ColorTargetFormat) -> Result<Self, Self::Error> {
        match format {
            ColorTargetFormat::Rgba16 => Ok(Self::Rgba16),
            ColorTargetFormat::Rgba32 => Ok(Self::Rgba32),
            ColorTargetFormat::Index8 => Err(RdpRasterError::GpuUnsupported(
                "8-bit intensity color targets use the CPU rasterizer".into(),
            )),
        }
    }
}

/// GPU-resident `wgpu` Compute RDP Tile Rasterizer implementing
/// [`RdpRasterBackend`] with lazy fence-guarded readback.
pub(crate) struct GpuRdpRasterBackend {
    backend_id: BackendInstanceId,
    device: wgpu::Device,
    queue: wgpu::Queue,
    tmem_bgl: wgpu::BindGroupLayout,
    raster_bgl: wgpu::BindGroupLayout,
    dispatch_bgl: wgpu::BindGroupLayout,
    fill_pipeline: wgpu::ComputePipeline,
    texrect_pipeline: wgpu::ComputePipeline,
    tri_pipeline: wgpu::ComputePipeline,
    batch_buffers: Option<BatchBuffers>,
    batch_buffers_gen: u64,
    dummy_depth_buf: wgpu::Buffer,
    next_surface_id: u64,
    next_z_buffer_id: u64,
    surfaces: HashMap<SurfaceId, GpuResidentSurface>,
    z_buffers: HashMap<ZBufferId, GpuResidentZBuffer>,
    sync_wait_total: u64,
}

impl GpuRdpRasterBackend {
    pub(crate) fn new(device: wgpu::Device, queue: wgpu::Queue) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fn64-rdp-tile-raster-wgsl"),
            source: wgpu::ShaderSource::Wgsl(rdp_tile_raster_wgsl().into()),
        });

        let storage_entry = |binding, read_only| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };

        let tmem_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-rdp-tmem-bgl"),
            entries: &[
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
            ],
        });

        let raster_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-rdp-raster-bgl"),
            entries: &[
                storage_entry(0, false),
                storage_entry(1, false),
                storage_entry(2, true),
                storage_entry(3, false),
            ],
        });

        let dispatch_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-rdp-dispatch-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(16),
                },
                count: None,
            }],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("fn64-rdp-tile-raster-layout"),
            bind_group_layouts: &[Some(&tmem_bgl), Some(&raster_bgl), Some(&dispatch_bgl)],
            immediate_size: 0,
        });

        let fill_pipeline = device.recorded_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("fn64-rdp-fill-rect-u32"),
            layout: Some(&pipeline_layout),
            module: &shader,
            entry_point: Some("rdp_fill_rect_u32"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });

        let texrect_pipeline = device.recorded_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("fn64-rdp-texrect-u32"),
            layout: Some(&pipeline_layout),
            module: &shader,
            entry_point: Some("rdp_texrect_u32"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });

        let tri_pipeline = device.recorded_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("fn64-rdp-raw-triangle-u32"),
            layout: Some(&pipeline_layout),
            module: &shader,
            entry_point: Some("rdp_raw_triangle_u32"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });

        let dummy_depth_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-rdp-dummy-depth"),
            size: 4,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });

        Self {
            backend_id: BackendInstanceId::mint(),
            device,
            queue,
            tmem_bgl,
            raster_bgl,
            dispatch_bgl,
            fill_pipeline,
            texrect_pipeline,
            tri_pipeline,
            batch_buffers: None,
            batch_buffers_gen: 0,
            dummy_depth_buf,
            next_surface_id: 0,
            next_z_buffer_id: 0,
            surfaces: HashMap::new(),
            z_buffers: HashMap::new(),
            sync_wait_total: 0,
        }
    }

    /// Returns the cumulative number of synchronous `device.poll(Wait)` calls
    /// performed by this backend (incremented only on lazy host readbacks).
    pub(crate) const fn sync_wait_total(&self) -> u64 {
        self.sync_wait_total
    }

    pub(crate) fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub(crate) fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// Reads back a standalone committed `color_cov_buf` (e.g., when a VI
    /// scanout footprint exceeds a single GPU color target and must fall back
    /// to CPU VI scanout without reading stale guest RDRAM).
    pub(crate) fn readback_color_cov_buffer(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: ColorTargetKey,
        color_cov_buf: &wgpu::Buffer,
    ) -> Result<(Vec<u8>, ColorCoverageState), RdpRasterError> {
        let words_per_pixel: u64 = match GpuColorFormat::try_from(key.format())? {
            GpuColorFormat::Rgba16 => 1,
            GpuColorFormat::Rgba32 => 2,
        };
        let copy_color_bytes = (key.extent().pixels() as u64) * 4 * words_per_pixel;
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-rdp-vi-fallback-staging"),
            size: copy_color_bytes.max(4),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("fn64-rdp-vi-fallback-readback"),
        });
        encoder.copy_buffer_to_buffer(color_cov_buf, 0, &staging, 0, copy_color_bytes);
        queue.submit([encoder.finish()]);

        let (tx, rx) = mpsc::channel();
        staging
            .slice(0..copy_color_bytes)
            .map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx.send(res);
            });
        #[cfg(feature = "field-costs")]
        let waiting =
            fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::GpuWait);
        let _ = device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(READBACK_TIMEOUT),
        });
        let result = (|| -> Result<(Vec<u8>, ColorCoverageState), RdpRasterError> {
            match rx.recv_timeout(READBACK_TIMEOUT) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return Err(RdpRasterError::GpuReadback(format!(
                        "vi fallback staging map failed: {e:?}"
                    )));
                }
                Err(_) => {
                    return Err(RdpRasterError::GpuReadback(
                        "vi fallback staging map timed out".into(),
                    ));
                }
            }
            #[cfg(feature = "field-costs")]
            drop(waiting);
            let view = staging
                .slice(0..copy_color_bytes)
                .get_mapped_range()
                .map_err(|e| RdpRasterError::GpuReadback(format!("vi fallback map range: {e:?}")))?;
            Self::unpack_color_u32_to_host(key, &view)
        })();
        staging.unmap();
        result
    }

    /// Exposes the device-resident `u32`-packed color+coverage storage buffer
    /// for zero-readback consumption by downstream GPU passes (e.g. VI scanout).
    pub(crate) fn gpu_color_cov_buffer(
        &self,
        surface: &ColorDepthSurfaceHandle,
    ) -> Result<&wgpu::Buffer, RdpRasterError> {
        if surface.backend_id() != self.backend_id {
            return Err(RdpRasterError::BackendMismatch {
                expected: self.backend_id,
                handle: surface.backend_id(),
            });
        }
        let resident = self
            .surfaces
            .get(&surface.id())
            .ok_or(RdpRasterError::UnknownSurface(surface.id()))?;
        Ok(&resident.color_cov_buf)
    }

    /// Exposes the device-resident `u32`-packed depth storage buffer for a
    /// resident [`ZBufferHandle`].
    pub(crate) fn gpu_z_buffer(
        &self,
        z_buffer: &ZBufferHandle,
    ) -> Result<&wgpu::Buffer, RdpRasterError> {
        if z_buffer.backend_id() != self.backend_id {
            return Err(RdpRasterError::BackendMismatch {
                expected: self.backend_id,
                handle: z_buffer.backend_id(),
            });
        }
        let resident = self
            .z_buffers
            .get(&z_buffer.id())
            .ok_or(RdpRasterError::UnknownZBuffer(z_buffer.id()))?;
        Ok(&resident.depth_buf)
    }

    fn ensure_batch_buffers(
        &mut self,
        ops_bytes_need: usize,
        tmem_need: usize,
        dispatch_need: usize,
    ) {
        let ops_bytes_need = ops_bytes_need.max(256);
        let tmem_need = tmem_need.max(1);
        let dispatch_need = dispatch_need.max(1);
        if let Some(bb) = &self.batch_buffers {
            if bb.ops_bytes_cap >= ops_bytes_need
                && bb.tmem_cap >= tmem_need
                && bb.dispatch_cap >= dispatch_need
            {
                return;
            }
        }
        let ops_bytes_cap = ops_bytes_need.next_power_of_two().max(4096);
        let tmem_cap = tmem_need.next_power_of_two().max(8);
        let dispatch_cap = dispatch_need.next_power_of_two().max(32);

        let align = self.device.limits().min_uniform_buffer_offset_alignment.max(16);
        let dispatch_stride = 16u32.div_ceil(align) * align;

        let ops_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-rdp-ops"),
            size: ops_bytes_cap as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tmem_bytes_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-rdp-tmem-bytes"),
            size: (tmem_cap * TMEM_BYTE_WORDS * 4) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tmem_validity_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-rdp-tmem-validity"),
            size: (tmem_cap * TMEM_VALIDITY_WORDS * 4) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tile_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-rdp-tmem-tiles"),
            size: (tmem_cap as u64) * TILE_BINDING_PARAMS_BYTES,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tmem_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-rdp-tmem-bg"),
            layout: &self.tmem_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: tmem_bytes_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: tmem_validity_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: tile_buf.as_entire_binding(),
                },
            ],
        });
        let dispatch_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-rdp-dispatch-indices"),
            size: u64::from(dispatch_stride) * (dispatch_cap as u64),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let dispatch_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-rdp-dispatch-bg"),
            layout: &self.dispatch_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &dispatch_buf,
                    offset: 0,
                    size: wgpu::BufferSize::new(16),
                }),
            }],
        });

        self.batch_buffers_gen = self.batch_buffers_gen.wrapping_add(1);
        self.batch_buffers = Some(BatchBuffers {
            ops_bytes_cap,
            tmem_cap,
            dispatch_cap,
            ops_buf,
            tmem_bytes_buf,
            tmem_validity_buf,
            tile_buf,
            tmem_bg,
            dispatch_buf,
            dispatch_bg,
            dispatch_stride,
        });
    }

    fn validate_tile_for_gpu(
        desc: crate::tmem::TileDescriptor,
        lut_mode: TextureLutMode,
        filter: TextureFilter,
    ) -> Result<(), RdpRasterError> {
        if filter == TextureFilter::Average {
            return Err(RdpRasterError::GpuUnsupported(
                "TextureFilter::Average is not yet admitted on GPU compute".into(),
            ));
        }
        match lut_mode {
            TextureLutMode::Disabled => {
                if desc.format() != ImageFormat::Rgba || desc.size() != PixelSize::Bits16 {
                    return Err(RdpRasterError::GpuUnsupported(format!(
                        "direct tile format {:?}/{:?} is not yet admitted on GPU compute",
                        desc.format(),
                        desc.size()
                    )));
                }
            }
            TextureLutMode::Rgba16 | TextureLutMode::Ia16 => {
                if desc.size() == PixelSize::Bits32 {
                    return Err(RdpRasterError::GpuUnsupported(
                        "32-bit TLUT tile is not admitted on GPU compute".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// The tile raster shader uploads no `SetConvert`/`SetKey*` registers,
    /// so a program reading `K4`/`K5`/`KEY_CENTER`/`KEY_SCALE` draws on the
    /// CPU lane.
    fn validate_combiner_constants(
        combiner: super::CombinerProgram,
    ) -> Result<(), RdpRasterError> {
        if combiner.reads_constant_registers() {
            return Err(RdpRasterError::GpuUnsupported(
                "combiner K4/K5/KEY_CENTER/KEY_SCALE inputs are not admitted on GPU compute".into(),
            ));
        }
        Ok(())
    }

    fn validate_passthrough_blender_and_dither(
        other_mode: crate::state::OtherMode,
        blend_registers: crate::targets::fragment::TexrectBlendRegisters,
        cycle_type: CycleType,
    ) -> Result<(), RdpRasterError> {
        let blend_state = blend_registers.mode_state(other_mode);
        let is_passthrough = |plan: PreparedBlendPlan| {
            matches!(
                plan,
                PreparedBlendPlan::CopySrc | PreparedBlendPlan::PassSrcOpaque
            )
        };
        let force_blend = other_mode.force_blend();
        let aa_en = other_mode.antialias_enabled();
        let image_read_en = other_mode.image_read_enabled();
        // With IM_RD clear every covered pixel wraps, so blend_en is FORCE_BL.
        let may_blend_true = force_blend || (aa_en && image_read_en);
        let may_blend_false = !force_blend;
        if (may_blend_true && !is_passthrough(PreparedBlendPlan::compile(blend_state, true)))
            || (may_blend_false && !is_passthrough(PreparedBlendPlan::compile(blend_state, false)))
        {
            return Err(RdpRasterError::GpuUnsupported(
                "non-passthrough blender mode is not yet admitted on GPU compute".into(),
            ));
        }
        if other_mode.alpha_compare() == AlphaCompare::Dither {
            return Err(RdpRasterError::GpuUnsupported(
                "AlphaCompare::Dither is not yet admitted on GPU compute".into(),
            ));
        }
        if cycle_type != CycleType::Copy
            && other_mode.alpha_dither() != AlphaDither::Disabled
            && other_mode.alpha_dither() != AlphaDither::Noise
        {
            return Err(RdpRasterError::GpuUnsupported(
                "ordered AlphaDither is not yet admitted on GPU compute".into(),
            ));
        }
        if cycle_type != CycleType::Copy
            && other_mode.clear_on_coverage()
            && blend_state.cycle_count() > 0
            && !matches!(
                blend_state.cycle(blend_state.cycle_count() - 1).m,
                crate::blend::BlendColorInput::Framebuffer
            )
            && !(blend_state.cycle_count() == 1
                && blend_state.cycle(0).m == crate::blend::BlendColorInput::Combined)
        {
            return Err(RdpRasterError::GpuUnsupported(
                "CLR_ON_CVG with non-framebuffer M (other than 1-cycle Combined) is not yet admitted on GPU compute".into(),
            ));
        }
        Ok(())
    }

    fn validate_gpu_texrect(
        key: ColorTargetKey,
        op: &RdpTexRectOp,
    ) -> Result<crate::targets::TexrectTileBinding, RdpRasterError> {
        if op.scissor().is_some_and(|s| s.mode() & 2 != 0) {
            return Err(RdpRasterError::GpuUnsupported(
                "TextureRectangle requires field scissoring".into(),
            ));
        }
        if op.sampling != super::TexrectSampling::Fixed {
            return Err(RdpRasterError::GpuUnsupported(
                "TextureRectangle requires per-pixel detail LOD on the CPU".into(),
            ));
        }
        // The compute shader can feed both combiner inputs from one
        // sampler when LOD selects the same tile, or only TEXEL1 is read.
        let tile0 = match (op.tile(), op.tile1()) {
            (Some(tile), None) => tile,
            (first, Some(tile))
                if op.other_mode().texture_lod() && first.is_none_or(|t| t == tile) =>
            {
                tile
            }
            (_, Some(_)) => {
                return Err(RdpRasterError::GpuUnsupported(
                    "dual-tile Texel1 TextureRectangle is not yet admitted on GPU compute".into(),
                ));
            }
            (None, None) => {
                return Err(RdpRasterError::GpuUnsupported(
                    "TextureRectangle without tile0 binding is not yet admitted on GPU compute".into(),
                ));
            }
        };
        Self::validate_tile_for_gpu(tile0.descriptor(), op.lut_mode(), op.filter())?;
        Self::validate_combiner_constants(op.combiner())?;
        Self::validate_passthrough_blender_and_dither(
            op.other_mode(),
            op.blend_registers(),
            op.combiner().cycle_type(),
        )?;
        // Guard against i32 overflow in WGSL `s_delta * s_idx` / `t_delta * t_idx`.
        if let crate::targets::PrimitiveClip::Visible(clipped) = clip_texrect_extent_for_cycle(
            op.draw(),
            op.scissor(),
            key.extent().width(),
            key.extent().height(),
            op.combiner().cycle_type(),
        ) {
            let (_, _, s_delta, t_delta, s_div, t_div, flipped) = op.draw().gpu_step_params();
            // Signed viewports can span more than i32::MAX pixels. The
            // CPU lane uses i64 for the endpoint division.
            if i32::try_from(s_div.max(t_div)).is_err() {
                return Err(RdpRasterError::GpuUnsupported(
                    "TextureRectangle span exceeds WGSL signed division range".into(),
                ));
            }
            let max_col = clipped.column_limit().saturating_sub(1) + op.draw().origin_offset_x();
            let max_row = clipped.row_limit().saturating_sub(1) + op.draw().origin_offset_y();
            let extra = i64::from(matches!(op.lod_fraction(), TexrectLodFraction::PerPixel(_)));
            let max_s_idx = if flipped { max_row } else { max_col } as i64 + extra;
            let max_t_idx = if flipped { max_col } else { max_row } as i64 + extra;
            if i32::try_from(max_s_idx).is_err()
                || i32::try_from(max_t_idx).is_err()
                || i32::try_from(i64::from(s_delta) * max_s_idx).is_err()
                || i32::try_from(i64::from(t_delta) * max_t_idx).is_err()
            {
                return Err(RdpRasterError::GpuUnsupported(
                    "TextureRectangle coordinate step overflows WGSL i32 product".into(),
                ));
            }
        }
        Ok(tile0)
    }

    fn validate_gpu_raw_triangle(op: &RdpRawTriangleOp) -> Result<(), RdpRasterError> {
        // The compute shader receives only whole-pixel bounds. The CPU and
        // reference paths can also clip samples and skip alternate lines.
        let rect = op.scissor;
        let edges = rect.upper_left_x() | rect.upper_left_y()
            | rect.lower_right_x() | rect.lower_right_y();
        if rect.mode() & 2 != 0 || edges & 3 != 0 {
            return Err(RdpRasterError::GpuUnsupported(
                "RawTriangle requires sample or field scissoring".into(),
            ));
        }
        if let Some(tex) = op.texture() {
            Self::validate_tile_for_gpu(tex.tile().descriptor(), tex.lut_mode(), tex.filter())?;
        }
        Self::validate_combiner_constants(op.combiner())?;
        Self::validate_passthrough_blender_and_dither(
            op.other_mode(),
            op.blend_registers(),
            op.combiner().cycle_type(),
        )?;
        Ok(())
    }

    fn encode_fill_op(
        key: ColorTargetKey,
        format_code: GpuColorFormat,
        op: RdpFillRectOp,
    ) -> [u8; FILL_OP_BYTES] {
        let rect = op.rect();
        let words = [
            key.extent().width(),
            format_code as u32,
            rect.x0(),
            rect.y0(),
            rect.width(),
            rect.height(),
            op.fill_color().value(),
            key.extent().pixels(),
        ];
        let mut out = [0u8; FILL_OP_BYTES];
        for (i, w) in words.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    fn encode_texrect_op(
        key: ColorTargetKey,
        format_code: GpuColorFormat,
        op: &RdpTexRectOp,
        tmem_state_idx: u32,
    ) -> Option<(u32, u32, [u8; TEXRECT_OP_BYTES])> {
        let crate::targets::PrimitiveClip::Visible(clipped) = clip_texrect_extent_for_cycle(
            op.draw(),
            op.scissor(),
            key.extent().width(),
            key.extent().height(),
            op.combiner().cycle_type(),
        ) else {
            return None;
        };
        let clipped_width = clipped.column_limit() - clipped.first_column();
        let clipped_height = clipped.row_limit() - clipped.first_row();
        let dst_x0 = op.draw().left() + clipped.first_column();
        let dst_y0 = op.draw().top() + clipped.first_row();
        let (s_start, t_start, s_delta, t_delta, s_div, t_div, flipped) =
            op.draw().gpu_step_params();
        let cycle_code = match op.combiner().cycle_type() {
            CycleType::Copy => 0u32,
            CycleType::OneCycle => 1u32,
            CycleType::TwoCycle => 2u32,
            CycleType::Fill => unreachable!("validated CombinerProgram excludes Fill"),
        };
        let mut flags = 0u32;
        if flipped {
            flags |= TEXRECT_FLAG_FLIPPED;
        }
        if op.filter() == TextureFilter::Bilinear {
            flags |= TEXRECT_FLAG_BILERP;
        }
        flags |= (cycle_code & 3) << TEXRECT_FLAG_CYCLE_SHIFT;
        if op.other_mode().alpha_compare() == AlphaCompare::Threshold {
            flags |= TEXRECT_FLAG_ALPHA_COMPARE_THRESHOLD;
        }
        let tile0_format = op
            .tile()
            .map(|tile| (tile.descriptor().format(), tile.descriptor().size()));
        if crate::targets::fragment::is_copy_rgba16_source(
            key.format(),
            op.combiner().cycle_type(),
            tile0_format,
        ) {
            flags |= TEXRECT_FLAG_COPY_RGBA16_ALPHA_BIT;
        }
        if op.coverage_mode().alpha_cvg_sel() == CoverageToggle::Enabled {
            flags |= TEXRECT_FLAG_ALPHA_CVG_SEL;
        }
        if op.coverage_mode().cvg_x_alpha() == CoverageToggle::Enabled {
            flags |= TEXRECT_FLAG_CVG_X_ALPHA;
        }
        let cvg_dst_code = match op.coverage_mode().destination() {
            CoverageDestination::Clamp => 0u32,
            CoverageDestination::Wrap => 1u32,
            CoverageDestination::Full => 2u32,
            CoverageDestination::Save => 3u32,
        };
        flags |= (cvg_dst_code & 3) << TEXRECT_FLAG_CVG_DST_SHIFT;
        if op.other_mode().image_read_enabled() {
            flags |= TEXRECT_FLAG_IMAGE_READ_EN;
        }
        if op.other_mode().force_blend() {
            flags |= TEXRECT_FLAG_FORCE_BLEND;
        }
        if op.other_mode().antialias_enabled() {
            flags |= TEXRECT_FLAG_AA_EN;
        }
        let blend_state = op.blend_registers().mode_state(op.other_mode());
        let clr_on_cvg_keeps_fb = op.other_mode().clear_on_coverage()
            && blend_state.cycle_count() > 0
            && blend_state.cycle(blend_state.cycle_count() - 1).m
                == crate::blend::BlendColorInput::Framebuffer;
        if clr_on_cvg_keeps_fb {
            flags |= TEXRECT_FLAG_COLOR_ON_CVG;
        }
        let rgb_dither_code = match op.other_mode().rgb_dither() {
            crate::state::RgbDither::Disabled | crate::state::RgbDither::Noise => 0u32,
            crate::state::RgbDither::MagicSquare => 1u32,
            crate::state::RgbDither::Bayer => 2u32,
        };
        flags |= (rgb_dither_code & 3) << FLAG_RGB_DITHER_SHIFT;

        let blend_alpha_threshold = u32::from(op.blend_registers().blend_color.rgba8()[3]);
        let combine = op.combiner().params();
        let shading = op.combiner().shading();
        let prim_u8 = shading.prim_color_rgba8();
        let prim = [
            f32::from(prim_u8[0]) / 255.0,
            f32::from(prim_u8[1]) / 255.0,
            f32::from(prim_u8[2]) / 255.0,
            f32::from(prim_u8[3]) / 255.0,
        ];
        let prim_lod_frac = shading.prim_lod_frac_normalized();
        let env_u8 = shading.env_color_rgba8();
        let env = [
            f32::from(env_u8[0]) / 255.0,
            f32::from(env_u8[1]) / 255.0,
            f32::from(env_u8[2]) / 255.0,
            f32::from(env_u8[3]) / 255.0,
        ];

        let (lod_fraction, lod_mode_min) = match op.lod_fraction() {
            TexrectLodFraction::Constant(fraction) => (fraction, 0u32),
            TexrectLodFraction::PerPixel(lod) => (
                0.0f32,
                (lod.detail_code() & 3) | 4 | ((lod.min_lod() & 31) << 8),
            ),
        };

        let words: [u32; TEXRECT_OP_BYTES / 4] = [
            key.extent().width(),
            format_code as u32,
            dst_x0,
            dst_y0,
            clipped_width,
            clipped_height,
            clipped.first_column() + op.draw().origin_offset_x(),
            clipped.first_row() + op.draw().origin_offset_y(),
            s_start as u32,
            t_start as u32,
            s_delta as u32,
            t_delta as u32,
            s_div,
            t_div,
            flags,
            tmem_state_idx,
            blend_alpha_threshold,
            combine.low(),
            combine.high(),
            prim_lod_frac.to_bits(),
            prim[0].to_bits(),
            prim[1].to_bits(),
            prim[2].to_bits(),
            prim[3].to_bits(),
            env[0].to_bits(),
            env[1].to_bits(),
            env[2].to_bits(),
            env[3].to_bits(),
            key.extent().pixels(),
            lod_fraction.to_bits(),
            lod_mode_min,
            0u32,
        ];
        let mut out = [0u8; TEXRECT_OP_BYTES];
        for (slot, word) in words.iter().enumerate() {
            out[slot * 4..slot * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        Some((clipped_width, clipped_height, out))
    }

    fn encode_raw_triangle_op(
        key: ColorTargetKey,
        format_code: GpuColorFormat,
        op: &RdpRawTriangleOp,
        tmem_state_idx: u32,
    ) -> [u8; TRI_OP_BYTES] {
        let tri = op.triangle();
        let bounds = op.bounds();
        let cycle_code = match op.combiner().cycle_type() {
            CycleType::OneCycle => 1u32,
            CycleType::TwoCycle => 2u32,
            CycleType::Copy | CycleType::Fill => {
                unreachable!("validated triangle excludes Copy/Fill")
            }
        };
        let mut flags = 0u32;
        if triangle_span::left_major(tri) {
            flags |= TRI_FLAG_LEFT_MAJOR;
        }
        if op.texture().is_some_and(|t| t.filter() == TextureFilter::Bilinear) {
            flags |= TRI_FLAG_BILERP;
        }
        flags |= (cycle_code & 3) << TRI_FLAG_CYCLE_SHIFT;
        if op.other_mode().alpha_compare() == AlphaCompare::Threshold {
            flags |= TRI_FLAG_ALPHA_COMPARE_THRESHOLD;
        }
        if op.coverage_mode().alpha_cvg_sel() == CoverageToggle::Enabled {
            flags |= TRI_FLAG_ALPHA_CVG_SEL;
        }
        if op.coverage_mode().cvg_x_alpha() == CoverageToggle::Enabled {
            flags |= TRI_FLAG_CVG_X_ALPHA;
        }
        let cvg_dst_code = match op.coverage_mode().destination() {
            CoverageDestination::Clamp => 0u32,
            CoverageDestination::Wrap => 1u32,
            CoverageDestination::Full => 2u32,
            CoverageDestination::Save => 3u32,
        };
        flags |= (cvg_dst_code & 3) << TRI_FLAG_CVG_DST_SHIFT;
        if op.other_mode().image_read_enabled() {
            flags |= TRI_FLAG_IMAGE_READ_EN;
        }
        if op.other_mode().force_blend() {
            flags |= TRI_FLAG_FORCE_BLEND;
        }
        if op.other_mode().antialias_enabled() {
            flags |= TRI_FLAG_AA_EN;
        }
        let blend_state = op.blend_registers().mode_state(op.other_mode());
        let clr_on_cvg_keeps_fb = op.other_mode().clear_on_coverage()
            && blend_state.cycle_count() > 0
            && blend_state.cycle(blend_state.cycle_count() - 1).m
                == crate::blend::BlendColorInput::Framebuffer;
        if clr_on_cvg_keeps_fb {
            flags |= TRI_FLAG_COLOR_ON_CVG;
        }
        let rgb_dither_code = match op.other_mode().rgb_dither() {
            crate::state::RgbDither::Disabled | crate::state::RgbDither::Noise => 0u32,
            crate::state::RgbDither::MagicSquare => 1u32,
            crate::state::RgbDither::Bayer => 2u32,
        };
        flags |= (rgb_dither_code & 3) << FLAG_RGB_DITHER_SHIFT;
        if tri.shade().is_some() {
            flags |= TRI_FLAG_HAS_SHADE;
        }
        if let Some(tex) = op.texture() {
            flags |= TRI_FLAG_HAS_TEX;
            if tex.perspective() == TexturePerspective::Perspective {
                flags |= TRI_FLAG_PERSPECTIVE;
            }
        }
        let dm = op.depth_mode();
        if dm.compare() == DepthToggle::Enabled {
            flags |= TRI_FLAG_Z_CMP;
        }
        if dm.update() == DepthToggle::Enabled {
            flags |= TRI_FLAG_Z_UPD;
        }
        if dm.source() == DepthSource::Primitive {
            flags |= TRI_FLAG_Z_SRC_PRIM;
        }
        let z_mode_code = match dm.surface_mode() {
            StateDepthMode::Opaque => 0u32,
            StateDepthMode::Interpenetrating => 1u32,
            StateDepthMode::Translucent => 2u32,
            StateDepthMode::Decal => 3u32,
        };
        flags |= (z_mode_code & 3) << TRI_FLAG_Z_MODE_SHIFT;

        let zero_plane = triangle_span::AttributePlane {
            base: 0,
            dx: 0,
            de: 0,
            dy: 0,
        };
        let shade_planes = tri
            .shade()
            .map(triangle_span::shade_planes)
            .unwrap_or([zero_plane; 4]);
        let tex_planes = tri
            .texture()
            .map(triangle_span::texture_planes)
            .unwrap_or([zero_plane; 3]);
        let (depth_plane, depth_delta_z, prim_z_working) =
            if dm.compare() == DepthToggle::Enabled || dm.update() == DepthToggle::Enabled {
                match dm.source() {
                    DepthSource::Pixel => {
                        let p = triangle_span::depth_plane(
                            tri.depth().expect("validated triangle carries depth"),
                        );
                        let dz = u32::from(triangle_span::depth_delta_z(p));
                        (p, dz, 0u32)
                    }
                    DepthSource::Primitive => {
                        let prim = op.prim_depth().expect("validated triangle carries prim depth");
                        (
                            zero_plane,
                            u32::from(prim.dz()),
                            u32::from(prim.z() & 0x7fff) << 3,
                        )
                    }
                }
            } else {
                (zero_plane, 0u32, 0u32)
            };

        let blend_alpha_threshold = u32::from(op.blend_registers().blend_color.rgba8()[3]);
        let combine = op.combiner().params();
        let shading = op.combiner().shading();
        let prim_u8 = shading.prim_color_rgba8();
        let prim = [
            f32::from(prim_u8[0]) / 255.0,
            f32::from(prim_u8[1]) / 255.0,
            f32::from(prim_u8[2]) / 255.0,
            f32::from(prim_u8[3]) / 255.0,
        ];
        let prim_lod_frac = shading.prim_lod_frac_normalized();
        let env_u8 = shading.env_color_rgba8();
        let env = [
            f32::from(env_u8[0]) / 255.0,
            f32::from(env_u8[1]) / 255.0,
            f32::from(env_u8[2]) / 255.0,
            f32::from(env_u8[3]) / 255.0,
        ];

        let mut words = [0u32; TRI_OP_BYTES / 4];
        words[0] = key.extent().width();
        words[1] = format_code as u32;
        words[2] = bounds.x0();
        words[3] = bounds.y0();
        words[4] = bounds.width();
        words[5] = bounds.height();
        words[6] = key.extent().pixels();
        words[7] = flags;
        words[8] = tri.yl() as u32;
        words[9] = tri.ym() as u32;
        words[10] = tri.yh() as u32;
        words[11] = tri.xl() as u32;
        words[12] = tri.xh() as u32;
        words[13] = tri.xm() as u32;
        words[14] = tri.dxldy() as u32;
        words[15] = tri.dxhdy() as u32;
        words[16] = tri.dxmdy() as u32;
        words[17] = tmem_state_idx;
        words[18] = blend_alpha_threshold;
        words[19] = combine.low();
        words[20] = combine.high();
        words[21] = prim_lod_frac.to_bits();
        words[22] = prim_z_working;
        words[23] = depth_delta_z;
        words[24] = prim[0].to_bits();
        words[25] = prim[1].to_bits();
        words[26] = prim[2].to_bits();
        words[27] = prim[3].to_bits();
        words[28] = env[0].to_bits();
        words[29] = env[1].to_bits();
        words[30] = env[2].to_bits();
        words[31] = env[3].to_bits();

        let all_planes = [
            shade_planes[0],
            shade_planes[1],
            shade_planes[2],
            shade_planes[3],
            tex_planes[0],
            tex_planes[1],
            tex_planes[2],
            depth_plane,
        ];
        for (i, plane) in all_planes.iter().enumerate() {
            let base = 32 + i * 4;
            words[base] = plane.base as u32;
            words[base + 1] = plane.dx as u32;
            words[base + 2] = plane.de as u32;
            words[base + 3] = plane.dy as u32;
        }

        let mut out = [0u8; TRI_OP_BYTES];
        for (slot, word) in words.iter().enumerate() {
            out[slot * 4..slot * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn pack_color_seed_to_u32(
        key: ColorTargetKey,
        seed: SurfaceSeed<'_>,
    ) -> Result<Vec<u32>, RdpRasterError> {
        let pixels = key.extent().pixels() as usize;
        match seed {
            SurfaceSeed::ZeroedFullCoverage => Ok(match GpuColorFormat::try_from(key.format())? {
                GpuColorFormat::Rgba16 => {
                    vec![0x0001u32 | ((u32::from(Coverage::FULL.count())) << 16); pixels]
                }
                GpuColorFormat::Rgba32 => {
                    let mut words = vec![0x0000_00e0u32; pixels * 2];
                    words[pixels..].fill(u32::from(Coverage::FULL.count()));
                    words
                }
            }),
            SurfaceSeed::Existing { bytes, coverage } => {
                validate_seed_bytes_and_coverage(key, bytes, coverage)?;
                match GpuColorFormat::try_from(key.format())? {
                    GpuColorFormat::Rgba16 => {
                        let mut words = Vec::with_capacity(pixels);
                        for (i, chunk) in bytes.chunks_exact(2).enumerate() {
                            let hw = u16::from_be_bytes([chunk[0], chunk[1]]);
                            let cov = u32::from(coverage.cells()[i]);
                            words.push(u32::from(hw) | (cov << 16));
                        }
                        Ok(words)
                    }
                    GpuColorFormat::Rgba32 => {
                        let mut words = Vec::with_capacity(pixels * 2);
                        for chunk in bytes.chunks_exact(4) {
                            words.push(u32::from_be_bytes([
                                chunk[0], chunk[1], chunk[2], chunk[3],
                            ]));
                        }
                        for &c in coverage.cells() {
                            words.push(u32::from(c));
                        }
                        Ok(words)
                    }
                }
            }
        }
    }

    fn pack_depth_seed_to_u32(
        key: ZBufferKey,
        seed: DepthSeed<'_>,
    ) -> Result<Vec<u32>, RdpRasterError> {
        let cells = materialize_depth_seed(key.extent(), seed)?;
        Ok(cells
            .into_iter()
            .map(|cell| {
                (cell.z & 0x3ffff)
                    | ((u32::from(cell.dz) & 0xf) << 18)
                    | ((cell.source as u32) << 22)
            })
            .collect())
    }

    fn unpack_color_u32_to_host(
        key: ColorTargetKey,
        raw_color: &[u8],
    ) -> Result<(Vec<u8>, ColorCoverageState), RdpRasterError> {
        let pixels = key.extent().pixels() as usize;
        let mut cov_cells = Vec::with_capacity(pixels);
        let bytes = match GpuColorFormat::try_from(key.format())? {
            GpuColorFormat::Rgba16 => {
                let mut bytes = Vec::with_capacity(pixels * 2);
                for (i, chunk) in raw_color.chunks_exact(4).take(pixels).enumerate() {
                    let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    let cov_raw = (word >> 16) & 0xf;
                    if cov_raw == 0 || cov_raw > 8 {
                        return Err(RdpRasterError::GpuReadback(format!(
                            "corrupt GPU RGBA16 coverage {cov_raw} at pixel {i}"
                        )));
                    }
                    bytes.push(((word >> 8) & 0xff) as u8);
                    bytes.push((word & 0xff) as u8);
                    cov_cells.push(cov_raw as u8);
                }
                bytes
            }
            GpuColorFormat::Rgba32 => {
                let mut bytes = Vec::with_capacity(pixels * 4);
                for chunk in raw_color.chunks_exact(4).take(pixels) {
                    bytes.push(chunk[3]);
                    bytes.push(chunk[2]);
                    bytes.push(chunk[1]);
                    bytes.push(chunk[0]);
                }
                for (i, chunk) in raw_color
                    .chunks_exact(4)
                    .skip(pixels)
                    .take(pixels)
                    .enumerate()
                {
                    let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    if word == 0 || word > 8 {
                        return Err(RdpRasterError::GpuReadback(format!(
                            "corrupt GPU RGBA32 coverage {word} at pixel {i}"
                        )));
                    }
                    cov_cells.push(word as u8);
                }
                bytes
            }
        };
        if cov_cells.len() != pixels {
            return Err(RdpRasterError::GpuReadback(format!(
                "truncated GPU readback buffer: expected {pixels} pixels, decoded {}",
                cov_cells.len()
            )));
        }
        let cov = ColorCoverageState::from_exact_cells(key.extent(), cov_cells);
        Ok((bytes, cov))
    }

    fn unpack_depth_u32_to_host(key: ZBufferKey, raw_depth: &[u8]) -> Result<Vec<DepthCell>, RdpRasterError> {
        let pixels = key.extent().pixels() as usize;
        let mut depth = Vec::with_capacity(pixels);
        for chunk in raw_depth.chunks_exact(4).take(pixels) {
            let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            depth.push(DepthCell {
                z: word & 0x3ffff,
                dz: ((word >> 18) & 0xf) as u8,
                source: match (word >> 22) & 3 {
                    0 => DepthCellSource::Image,
                    1 => DepthCellSource::DrawnPending,
                    2 => DepthCellSource::DrawnSynced,
                    _ => {
                        return Err(RdpRasterError::GpuReadback(format!(
                            "corrupt GPU depth cell {word:#010x}"
                        )))
                    }
                },
            });
        }
        Ok(depth)
    }
}

impl RdpRasterBackend for GpuRdpRasterBackend {
    fn create_surface(
        &mut self,
        key: ColorTargetKey,
        seed: SurfaceSeed<'_>,
    ) -> Result<ColorDepthSurfaceHandle, RdpRasterError> {
        let color_words = Self::pack_color_seed_to_u32(key, seed)?;
        let color_byte_size = (color_words.len() * 4) as u64;
        let color_cov_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-rdp-surface-color-cov"),
            size: color_byte_size.max(4),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let status_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-rdp-surface-status"),
            size: 4,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let color_bytes: Vec<u8> = color_words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.queue.write_buffer(&color_cov_buf, 0, &color_bytes);
        self.queue
            .write_buffer(&status_buf, 0, &STATUS_ALL_OK.to_le_bytes());

        let id = SurfaceId::new(self.next_surface_id);
        self.next_surface_id += 1;
        let handle =
            ColorDepthSurfaceHandle::new(self.backend_id, id, key, SurfaceResidency::GpuResident);
        self.surfaces.insert(
            id,
            GpuResidentSurface {
                key,
                generation: handle.generation(),
                color_cov_buf,
                status_buf,
                status_staging: None,
                staging_buf: None,
                cached_raster_bg: None,
                cached_readback: None,
            },
        );
        Ok(handle)
    }

    fn create_z_buffer(
        &mut self,
        key: ZBufferKey,
        seed: DepthSeed<'_>,
    ) -> Result<ZBufferHandle, RdpRasterError> {
        let depth_words = Self::pack_depth_seed_to_u32(key, seed)?;
        let depth_byte_size = (depth_words.len() * 4) as u64;
        let depth_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-rdp-z-buffer"),
            size: depth_byte_size.max(4),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let depth_bytes: Vec<u8> = depth_words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.queue.write_buffer(&depth_buf, 0, &depth_bytes);

        let id = ZBufferId::new(self.next_z_buffer_id);
        self.next_z_buffer_id += 1;
        let handle = ZBufferHandle::new(self.backend_id, id, key, SurfaceResidency::GpuResident);
        self.z_buffers.insert(
            id,
            GpuResidentZBuffer {
                key,
                generation: handle.generation(),
                depth_buf,
                depth_staging: None,
                cached_readback: None,
            },
        );
        Ok(handle)
    }

    /// Submits a validated [`RdpDrawBatch`] asynchronously with **0**
    /// `device.poll(Wait)` stalls.
    ///
    /// Note on error timing vs. [`super::cpu::CpuRdpRasterBackend`]: static
    /// validation failures are rejected synchronously here before GPU work is
    /// enqueued, whereas per-pixel runtime traps detected in WGSL (unwritten
    /// TMEM reads or `Interpenetrating` + `IM_RD` wrap) latch into the surface's
    /// sticky GPU status word and are surfaced loudly on the next
    /// [`Self::readback_surface`] call so `submit_batch` stays stall-free.
    fn submit_batch(
        &mut self,
        surface: &mut ColorDepthSurfaceHandle,
        depth: RdpBatchDepthAttachment<'_>,
        batch: &RdpDrawBatch,
    ) -> Result<BatchSubmitFences, RdpRasterError> {
        if surface.backend_id() != self.backend_id {
            return Err(RdpRasterError::BackendMismatch {
                expected: self.backend_id,
                handle: surface.backend_id(),
            });
        }
        let resident_key = {
            let resident = self
                .surfaces
                .get(&surface.id())
                .ok_or(RdpRasterError::UnknownSurface(surface.id()))?;
            if batch.target_key() != resident.key {
                return Err(RdpRasterError::TargetKeyMismatch {
                    surface: resident.key,
                    batch: batch.target_key(),
                });
            }
            if surface.generation() != resident.generation {
                return Err(RdpRasterError::InvalidReadbackFence {
                    surface: surface.id(),
                    surface_gen: resident.generation,
                    fence_surface: surface.id(),
                    fence_gen: surface.generation(),
                });
            }
            resident.key
        };
        if batch.requires_depth() && matches!(depth, RdpBatchDepthAttachment::None) {
            return Err(RdpRasterError::MissingDepthAttachment);
        }
        let bound_z_id = match &depth {
            RdpBatchDepthAttachment::None => None,
            RdpBatchDepthAttachment::Bound(z_handle) => {
                if z_handle.backend_id() != self.backend_id {
                    return Err(RdpRasterError::BackendMismatch {
                        expected: self.backend_id,
                        handle: z_handle.backend_id(),
                    });
                }
                let rz = self
                    .z_buffers
                    .get(&z_handle.id())
                    .ok_or(RdpRasterError::UnknownZBuffer(z_handle.id()))?;
                if rz.key.extent() != resident_key.extent() {
                    return Err(RdpRasterError::DepthExtentMismatch {
                        color: resident_key.extent(),
                        depth: rz.key.extent(),
                    });
                }
                if z_handle.generation() != rz.generation {
                    return Err(RdpRasterError::InvalidZReadbackFence {
                        z_buffer: z_handle.id(),
                        z_gen: rz.generation,
                        fence_z: z_handle.id(),
                        fence_gen: z_handle.generation(),
                    });
                }
                Some(z_handle.id())
            }
        };

        // Validate all commands up front before touching GPU state.
        let mut ops_bytes = Vec::new();
        let mut tmem_bytes_all = Vec::new();
        let mut tmem_validity_all = Vec::new();
        let mut tile_params_all = Vec::new();
        let mut tmem_dedup: Vec<(TmemSnapshotId, [u8; TILE_BINDING_PARAMS_BYTES as usize])> =
            Vec::new();

        let mut register_tmem = |tmem_id: TmemSnapshotId,
                                 proj: &crate::tmem::TmemGpuProjection,
                                 tile_bytes: [u8; TILE_BINDING_PARAMS_BYTES as usize]|
         -> u32 {
            let key = (tmem_id, tile_bytes);
            if let Some(pos) = tmem_dedup.iter().position(|k| *k == key) {
                pos as u32
            } else {
                let idx = tmem_dedup.len() as u32;
                tmem_bytes_all.extend_from_slice(&proj.bytes);
                for word in proj.validity_words {
                    tmem_validity_all.extend_from_slice(&word.to_le_bytes());
                }
                tile_params_all.extend_from_slice(&tile_bytes);
                tmem_dedup.push(key);
                idx
            }
        };

        let format_code = GpuColorFormat::try_from(resident_key.format())?;
        enum EncodedDispatch {
            Fill { word_offset: u32, wg_x: u32, wg_y: u32 },
            TexRect { word_offset: u32, wg_x: u32, wg_y: u32 },
            RawTriangle { word_offset: u32, wg_x: u32, wg_y: u32 },
        }
        let mut dispatches = Vec::with_capacity(batch.commands().len());
        // Counted once the whole batch encodes, so a batch that falls back
        // to the CPU raster is counted there instead.
        let mut power_on = PowerOnCensus::default();

        for cmd in batch.commands() {
            match cmd {
                RdpDrawCommand::FillRect(op) => {
                    if op.rect().row_step() != 1 {
                        return Err(RdpRasterError::GpuUnsupported(
                            "FillRectangle requires field scissoring".into(),
                        ));
                    }
                    let r = op.rect();
                    let word_offset = (ops_bytes.len() / 4) as u32;
                    ops_bytes.extend_from_slice(&Self::encode_fill_op(
                        resident_key,
                        format_code,
                        *op,
                    ));
                    dispatches.push(EncodedDispatch::Fill {
                        word_offset,
                        wg_x: r.width().div_ceil(8),
                        wg_y: r.height().div_ceil(8),
                    });
                }
                RdpDrawCommand::TexRect(op) => {
                    let tile0 = Self::validate_gpu_texrect(resident_key, op)?;
                    let tile = TileBindingParams::bound(tile0.descriptor(), tile0.size())
                        .with_lut_mode(op.lut_mode());
                    power_on.tiles += u32::from(tile0.reads_power_on());
                    power_on.observe_footprint(op.tmem().projection(), tile);
                    let tile_bytes = tile.to_bytes();
                    let tmem_idx =
                        register_tmem(op.tmem().id(), op.tmem().projection(), tile_bytes);
                    if let Some((w, h, encoded)) =
                        Self::encode_texrect_op(resident_key, format_code, op, tmem_idx)
                    {
                        let word_offset = (ops_bytes.len() / 4) as u32;
                        ops_bytes.extend_from_slice(&encoded);
                        dispatches.push(EncodedDispatch::TexRect {
                            word_offset,
                            wg_x: w.div_ceil(8),
                            wg_y: h.div_ceil(8),
                        });
                    }
                }
                RdpDrawCommand::RawTriangle(op) => {
                    Self::validate_gpu_raw_triangle(op)?;
                    let tmem_idx = match op.texture() {
                        Some(tex) => {
                            let tile = TileBindingParams::bound(
                                tex.tile().descriptor(),
                                tex.tile().size(),
                            )
                            .with_lut_mode(tex.lut_mode());
                            power_on.observe_footprint(tex.tmem().projection(), tile);
                            let tile_bytes = tile.to_bytes();
                            register_tmem(tex.tmem().id(), tex.tmem().projection(), tile_bytes)
                        }
                        None => 0u32,
                    };
                    let encoded =
                        Self::encode_raw_triangle_op(resident_key, format_code, op, tmem_idx);
                    let b = op.bounds();
                    let word_offset = (ops_bytes.len() / 4) as u32;
                    ops_bytes.extend_from_slice(&encoded);
                    dispatches.push(EncodedDispatch::RawTriangle {
                        word_offset,
                        wg_x: b.width().div_ceil(8),
                        wg_y: b.height().div_ceil(8),
                    });
                }
            }
        }

        power_on.count();
        self.ensure_batch_buffers(ops_bytes.len(), tmem_dedup.len(), dispatches.len());
        let bb_gen = self.batch_buffers_gen;
        let bb = self.batch_buffers.as_ref().expect("batch buffers ensured");

        if !ops_bytes.is_empty() {
            self.queue.write_buffer(&bb.ops_buf, 0, &ops_bytes);
        }
        if !tmem_bytes_all.is_empty() {
            self.queue
                .write_buffer(&bb.tmem_bytes_buf, 0, &tmem_bytes_all);
            self.queue
                .write_buffer(&bb.tmem_validity_buf, 0, &tmem_validity_all);
            self.queue.write_buffer(&bb.tile_buf, 0, &tile_params_all);
        }

        // Write dynamic uniform dispatch word offsets (one aligned slot per command).
        let stride = bb.dispatch_stride as usize;
        let mut dispatch_data = vec![0u8; stride * dispatches.len().max(1)];
        for (i, d) in dispatches.iter().enumerate() {
            let word_offset = match *d {
                EncodedDispatch::Fill { word_offset, .. }
                | EncodedDispatch::TexRect { word_offset, .. }
                | EncodedDispatch::RawTriangle { word_offset, .. } => word_offset,
            };
            dispatch_data[i * stride..i * stride + 4].copy_from_slice(&word_offset.to_le_bytes());
        }
        self.queue.write_buffer(&bb.dispatch_buf, 0, &dispatch_data);

        let depth_buf_ref = match bound_z_id {
            Some(z_id) => &self
                .z_buffers
                .get(&z_id)
                .expect("z_buffer checked above")
                .depth_buf,
            None => &self.dummy_depth_buf,
        };
        let resident = self
            .surfaces
            .get_mut(&surface.id())
            .expect("surface checked above");
        let need_new_bg = resident
            .cached_raster_bg
            .as_ref()
            .is_none_or(|(g, z, _)| *g != bb_gen || *z != bound_z_id);
        if need_new_bg {
            let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("fn64-rdp-raster-bg"),
                layout: &self.raster_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: resident.color_cov_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: depth_buf_ref.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: bb.ops_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: resident.status_buf.as_entire_binding(),
                    },
                ],
            });
            resident.cached_raster_bg = Some((bb_gen, bound_z_id, bg));
        }
        let raster_bg = &resident
            .cached_raster_bg
            .as_ref()
            .expect("raster bind group cached")
            .2;

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-rdp-tile-batch-encoder"),
            });
        if !dispatches.is_empty() {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fn64-rdp-tile-batch"),
                timestamp_writes: None,
            });
            pass.set_bind_group(0, &bb.tmem_bg, &[]);
            pass.set_bind_group(1, raster_bg, &[]);
            for (i, d) in dispatches.iter().enumerate() {
                let dyn_offset = (i as u32) * bb.dispatch_stride;
                match *d {
                    EncodedDispatch::Fill { wg_x, wg_y, .. } => {
                        pass.set_pipeline(&self.fill_pipeline);
                        pass.set_bind_group(2, &bb.dispatch_bg, &[dyn_offset]);
                        pass.dispatch_workgroups(wg_x, wg_y, 1);
                    }
                    EncodedDispatch::TexRect { wg_x, wg_y, .. } => {
                        pass.set_pipeline(&self.texrect_pipeline);
                        pass.set_bind_group(2, &bb.dispatch_bg, &[dyn_offset]);
                        pass.dispatch_workgroups(wg_x, wg_y, 1);
                    }
                    EncodedDispatch::RawTriangle { wg_x, wg_y, .. } => {
                        pass.set_pipeline(&self.tri_pipeline);
                        pass.set_bind_group(2, &bb.dispatch_bg, &[dyn_offset]);
                        pass.dispatch_workgroups(wg_x, wg_y, 1);
                    }
                }
            }
        }
        // Submit without polling: 0 device.poll(Wait) stalls on submit_batch!
        self.queue.submit([encoder.finish()]);

        let gen = surface.advance_generation();
        resident.generation = gen;
        resident.cached_readback = None;
        let color_fence = ReadbackFence::new(self.backend_id, surface.id(), gen);
        let depth_fence = match depth {
            RdpBatchDepthAttachment::None => None,
            RdpBatchDepthAttachment::Bound(z_handle) => {
                if batch.updates_depth() {
                    let z_gen = z_handle.advance_generation();
                    let rz = self
                        .z_buffers
                        .get_mut(&z_handle.id())
                        .expect("z_buffer checked above");
                    rz.generation = z_gen;
                    rz.cached_readback = None;
                    Some(ZBufferReadbackFence::new(
                        self.backend_id,
                        z_handle.id(),
                        z_gen,
                    ))
                } else {
                    Some(ZBufferReadbackFence::new(
                        self.backend_id,
                        z_handle.id(),
                        z_handle.generation(),
                    ))
                }
            }
        };
        Ok(BatchSubmitFences::new(color_fence, depth_fence))
    }

    fn readback_surface(
        &mut self,
        surface: &ColorDepthSurfaceHandle,
        fence: ReadbackFence,
    ) -> Result<SurfaceReadback, RdpRasterError> {
        if surface.backend_id() != self.backend_id {
            return Err(RdpRasterError::BackendMismatch {
                expected: self.backend_id,
                handle: surface.backend_id(),
            });
        }
        if fence.backend_id() != self.backend_id {
            return Err(RdpRasterError::BackendMismatch {
                expected: self.backend_id,
                handle: fence.backend_id(),
            });
        }
        let resident = self
            .surfaces
            .get_mut(&surface.id())
            .ok_or(RdpRasterError::UnknownSurface(surface.id()))?;
        if fence.surface_id() != surface.id()
            || fence.generation() != resident.generation
            || surface.generation() != resident.generation
        {
            return Err(RdpRasterError::InvalidReadbackFence {
                surface: surface.id(),
                surface_gen: resident.generation,
                fence_surface: fence.surface_id(),
                fence_gen: fence.generation(),
            });
        }
        if let Some(cached) = &resident.cached_readback {
            return Ok(cached.clone());
        }

        let words_per_pixel: u64 = match GpuColorFormat::try_from(resident.key.format())? {
            GpuColorFormat::Rgba16 => 1,
            GpuColorFormat::Rgba32 => 2,
        };
        let copy_color_bytes = (resident.key.extent().pixels() as u64) * 4 * words_per_pixel;
        let staging = resident
            .staging_buf
            .get_or_insert_with(|| {
                self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("fn64-rdp-surface-staging"),
                    size: copy_color_bytes.max(4),
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                })
            })
            .clone();
        let status_staging = resident
            .status_staging
            .get_or_insert_with(|| {
                self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("fn64-rdp-surface-status-staging"),
                    size: 4,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                })
            })
            .clone();

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-rdp-lazy-readback"),
            });
        encoder.copy_buffer_to_buffer(&resident.color_cov_buf, 0, &staging, 0, copy_color_bytes);
        encoder.copy_buffer_to_buffer(&resident.status_buf, 0, &status_staging, 0, 4);
        self.queue.submit([encoder.finish()]);

        let (tx_color, rx_color) = mpsc::channel();
        let (tx_status, rx_status) = mpsc::channel();
        staging
            .slice(0..copy_color_bytes)
            .map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx_color.send(res);
            });
        status_staging
            .slice(0..4)
            .map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx_status.send(res);
            });
        self.sync_wait_total += 1;
        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(READBACK_TIMEOUT),
        });

        let color_res = rx_color.recv_timeout(READBACK_TIMEOUT);
        let status_res = rx_status.recv_timeout(READBACK_TIMEOUT);
        let result = (|| -> Result<(Vec<u8>, ColorCoverageState), RdpRasterError> {
            match color_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return Err(RdpRasterError::GpuReadback(format!(
                        "color staging map failed: {e:?}"
                    )));
                }
                Err(_) => {
                    return Err(RdpRasterError::GpuReadback(
                        "color staging map callback timed out".into(),
                    ));
                }
            }
            match status_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return Err(RdpRasterError::GpuReadback(format!(
                        "status staging map failed: {e:?}"
                    )));
                }
                Err(_) => {
                    return Err(RdpRasterError::GpuReadback(
                        "status staging map callback timed out".into(),
                    ));
                }
            }
            let status_view = status_staging
                .slice(0..4)
                .get_mapped_range()
                .map_err(|e| RdpRasterError::GpuReadback(format!("status map range: {e:?}")))?;
            let status_word = u32::from_le_bytes([
                status_view[0],
                status_view[1],
                status_view[2],
                status_view[3],
            ]);
            drop(status_view);
            if status_word != STATUS_ALL_OK {
                return Err(RdpRasterError::GpuShaderTrap {
                    status_code: status_word,
                });
            }
            let color_view = staging
                .slice(0..copy_color_bytes)
                .get_mapped_range()
                .map_err(|e| RdpRasterError::GpuReadback(format!("color map range: {e:?}")))?;
            let unpacked = Self::unpack_color_u32_to_host(resident.key, &color_view)?;
            drop(color_view);
            Ok(unpacked)
        })();

        // Always unmap all staging buffers; on error drop them so no pending/mapped
        // buffer can poison subsequent draws.
        staging.unmap();
        status_staging.unmap();
        let (bytes, coverage) = match result {
            Ok(pair) => pair,
            Err(err) => {
                resident.staging_buf = None;
                resident.status_staging = None;
                return Err(err);
            }
        };

        let readback = SurfaceReadback {
            key: resident.key,
            generation: resident.generation,
            bytes,
            coverage,
        };
        resident.cached_readback = Some(readback.clone());
        Ok(readback)
    }

    fn readback_z_buffer(
        &mut self,
        z_buffer: &ZBufferHandle,
        fence: ZBufferReadbackFence,
    ) -> Result<ZBufferReadback, RdpRasterError> {
        if z_buffer.backend_id() != self.backend_id {
            return Err(RdpRasterError::BackendMismatch {
                expected: self.backend_id,
                handle: z_buffer.backend_id(),
            });
        }
        if fence.backend_id() != self.backend_id {
            return Err(RdpRasterError::BackendMismatch {
                expected: self.backend_id,
                handle: fence.backend_id(),
            });
        }
        let resident = self
            .z_buffers
            .get_mut(&z_buffer.id())
            .ok_or(RdpRasterError::UnknownZBuffer(z_buffer.id()))?;
        if fence.z_buffer_id() != z_buffer.id()
            || fence.generation() != resident.generation
            || z_buffer.generation() != resident.generation
        {
            return Err(RdpRasterError::InvalidZReadbackFence {
                z_buffer: z_buffer.id(),
                z_gen: resident.generation,
                fence_z: fence.z_buffer_id(),
                fence_gen: fence.generation(),
            });
        }
        if let Some(cached) = &resident.cached_readback {
            return Ok(cached.clone());
        }

        let copy_depth_bytes = (resident.key.extent().pixels() as u64) * 4;
        let depth_staging = resident
            .depth_staging
            .get_or_insert_with(|| {
                self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("fn64-rdp-z-buffer-staging"),
                    size: copy_depth_bytes.max(4),
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                })
            })
            .clone();

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-rdp-lazy-z-readback"),
            });
        encoder.copy_buffer_to_buffer(&resident.depth_buf, 0, &depth_staging, 0, copy_depth_bytes);
        self.queue.submit([encoder.finish()]);

        let (tx_depth, rx_depth) = mpsc::channel();
        depth_staging
            .slice(0..copy_depth_bytes)
            .map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx_depth.send(res);
            });
        self.sync_wait_total += 1;
        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(READBACK_TIMEOUT),
        });

        let depth_res = rx_depth.recv_timeout(READBACK_TIMEOUT);
        let result = (|| -> Result<Vec<DepthCell>, RdpRasterError> {
            match depth_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return Err(RdpRasterError::GpuReadback(format!(
                        "depth staging map failed: {e:?}"
                    )));
                }
                Err(_) => {
                    return Err(RdpRasterError::GpuReadback(
                        "depth staging map callback timed out".into(),
                    ));
                }
            }
            let depth_view = depth_staging
                .slice(0..copy_depth_bytes)
                .get_mapped_range()
                .map_err(|e| RdpRasterError::GpuReadback(format!("depth map range: {e:?}")))?;
            let cells = Self::unpack_depth_u32_to_host(resident.key, &depth_view)?;
            drop(depth_view);
            Ok(cells)
        })();

        depth_staging.unmap();
        let cells = match result {
            Ok(c) => c,
            Err(err) => {
                resident.depth_staging = None;
                return Err(err);
            }
        };

        let readback = ZBufferReadback {
            key: resident.key,
            generation: resident.generation,
            cells,
        };
        resident.cached_readback = Some(readback.clone());
        Ok(readback)
    }

    fn release_surface(&mut self, surface: ColorDepthSurfaceHandle) -> Result<(), RdpRasterError> {
        if surface.backend_id() != self.backend_id {
            return Err(RdpRasterError::BackendMismatch {
                expected: self.backend_id,
                handle: surface.backend_id(),
            });
        }
        self.surfaces
            .remove(&surface.id())
            .ok_or(RdpRasterError::UnknownSurface(surface.id()))?;
        Ok(())
    }

    fn release_z_buffer(&mut self, z_buffer: ZBufferHandle) -> Result<(), RdpRasterError> {
        if z_buffer.backend_id() != self.backend_id {
            return Err(RdpRasterError::BackendMismatch {
                expected: self.backend_id,
                handle: z_buffer.backend_id(),
            });
        }
        self.z_buffers
            .remove(&z_buffer.id())
            .ok_or(RdpRasterError::UnknownZBuffer(z_buffer.id()))?;
        Ok(())
    }
}

/// Power-on state the draws of one encoded batch sample. The GPU raster
/// reads never-loaded TMEM as zero without reporting it, so each draw whose
/// tile footprint covers such a word counts here, as does each draw bound
/// to a power-on tile.
#[derive(Default)]
struct PowerOnCensus {
    tiles: u32,
    footprints: u32,
}

impl PowerOnCensus {
    fn observe_footprint(
        &mut self,
        projection: &crate::tmem::TmemGpuProjection,
        tile: TileBindingParams,
    ) {
        if fn64_diag::armed() && projection.tile_footprint_has_unwritten(tile) {
            self.footprints += 1;
        }
    }

    fn count(self) {
        for _ in 0..self.tiles {
            fn64_diag::hit(fn64_diag::Kind::NeverWritten, "rdp.tile_unset");
        }
        for _ in 0..self.footprints {
            fn64_diag::hit(fn64_diag::Kind::NeverWritten, "tmem.gpu_tile_footprint");
        }
    }
}

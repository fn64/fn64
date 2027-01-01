//! Zero-readback GPU VI scanout pass (`wgpu` compute implementation of
//! [`ViScanoutPass`]).
//!
//! All six VI stages (decode, dither restoration, silhouette AA, divot median,
//! separable U2.10 bilinear/replicate resampling, and gamma/gamma-dither) run
//! in exact integer arithmetic on the GPU via `shaders/vi_scanout.wgsl`.
//! Intermediate planes, staging buffers, and bind groups are pooled across
//! frames and only reallocated when source or output dimensions grow.

use crate::pipeline_timing::PipelineDevice;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use fn64_render::RenderError;

use super::pass::{
    GpuFramebufferBacking, PresentTarget, ViDimensions, ViDitherRestore, ViDivotFilter,
    ViFilterConfig, ViGammaDither, ViGammaMode, ViPixelFormat, ViResamplingMode,
    ViScanoutBackendKind, ViScanoutPass, ViScanoutReceipt, ViScanoutRequest, ViScanoutSource,
    ViSilhouetteAa,
};
use crate::shader_manifest::VI_SCANOUT_WGSL;

pub(super) const FLAG_FORMAT_RGBA32: u32 = 1 << 0;
pub(super) const FLAG_DITHER_RESTORE: u32 = 1 << 1;
pub(super) const FLAG_SILHOUETTE_AA: u32 = 1 << 2;
pub(super) const FLAG_SILHOUETTE_INTERLACED: u32 = 1 << 3;
pub(super) const FLAG_DIVOT: u32 = 1 << 4;
pub(super) const FLAG_BILINEAR: u32 = 1 << 5;
pub(super) const FLAG_GAMMA: u32 = 1 << 6;
pub(super) const FLAG_GAMMA_DITHER: u32 = 1 << 7;
pub(super) const FLAG_DEBLUR: u32 = 1 << 8;
pub(super) const FLAG_HAS_EXTERNAL_COV: u32 = 1 << 9;

#[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
const UNIFORM_BYTES: u64 = 48; // 12 x u32
const READBACK_TIMEOUT: Duration = Duration::from_secs(5);
const RESIDENT_TEXTURE_POOL_SLOTS: usize = 4;

#[derive(Copy, Clone)]
struct ViScanoutUniformWords([u32; 12]);

impl ViScanoutUniformWords {
    fn encode(
        src: ViDimensions,
        dst: ViDimensions,
        format: ViPixelFormat,
        filters: ViFilterConfig,
        origin_offset_bytes: u32,
        has_external_cov: bool,
    ) -> Self {
        let mut flags = 0u32;
        if format == ViPixelFormat::Rgba32 {
            flags |= FLAG_FORMAT_RGBA32;
        }
        if filters.dither_restore() == ViDitherRestore::Enabled {
            flags |= FLAG_DITHER_RESTORE;
        }
        match filters.silhouette_aa() {
            ViSilhouetteAa::Disabled => {}
            ViSilhouetteAa::Progressive => flags |= FLAG_SILHOUETTE_AA,
            ViSilhouetteAa::Interlaced => {
                flags |= FLAG_SILHOUETTE_AA | FLAG_SILHOUETTE_INTERLACED;
            }
        }
        if filters.divot() == ViDivotFilter::Enabled {
            flags |= FLAG_DIVOT;
        }
        if filters.resampling() == ViResamplingMode::Bilinear {
            flags |= FLAG_BILINEAR;
        }
        if filters.gamma() == ViGammaMode::SqrtGamma {
            flags |= FLAG_GAMMA;
        }
        let (seed_lo, seed_hi) = match filters.gamma_dither() {
            ViGammaDither::Disabled => (0u32, 0u32),
            ViGammaDither::Enabled { noise_seed } => {
                flags |= FLAG_GAMMA_DITHER;
                (noise_seed.0 as u32, (noise_seed.0 >> 32) as u32)
            }
        };
        if filters.deblur().is_crisp() {
            flags |= FLAG_DEBLUR;
        }
        if has_external_cov {
            flags |= FLAG_HAS_EXTERNAL_COV;
        }
        let axes = filters.axes();
        Self([
            src.width(),
            src.height(),
            dst.width(),
            dst.height(),
            flags,
            origin_offset_bytes,
            u32::from(axes.x.offset_u2_10()),
            u32::from(axes.x.step_u2_10()),
            u32::from(axes.y.offset_u2_10()),
            u32::from(axes.y.step_u2_10()),
            seed_lo,
            seed_hi,
        ])
    }

    fn as_bytes(&self) -> [u8; 48] {
        let mut out = [0u8; 48];
        for (i, word) in self.0.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }
}

struct PooledPlaneResources {
    pixel_capacity: usize,
    plane_a: wgpu::Buffer,
    plane_b: wgpu::Buffer,
    cov_buf: wgpu::Buffer,
    filter_a_to_b_bg: wgpu::BindGroup,
    filter_b_to_a_bg: wgpu::BindGroup,
}

struct PooledOutputResources {
    pixel_capacity: usize,
    output_buf: wgpu::Buffer,
    staging_buf: wgpu::Buffer,
    resample_a_to_out_bg: wgpu::BindGroup,
    resample_b_to_out_bg: wgpu::BindGroup,
}

struct PooledCpuUploadResources {
    rdram_byte_capacity: usize,
    cov_pixel_capacity: usize,
    rdram_buf: wgpu::Buffer,
    cov_buf: wgpu::Buffer,
    decode_bg: wgpu::BindGroup,
    plane_generation: u64,
}

/// Pooled zero-readback GPU VI scanout pass.
pub(crate) struct GpuViScanoutPass {
    device: wgpu::Device,
    device_token: crate::GpuDeviceToken,
    queue: wgpu::Queue,
    uniform_buf: wgpu::Buffer,
    uniform_bg: wgpu::BindGroup,
    dummy_cov_buf: wgpu::Buffer,
    decode_rdram_bgl: wgpu::BindGroupLayout,
    decode_tex_bgl: wgpu::BindGroupLayout,
    filter_bgl: wgpu::BindGroupLayout,
    resample_buf_bgl: wgpu::BindGroupLayout,
    resample_tex_bgl: wgpu::BindGroupLayout,
    decode_rdram_pipeline: wgpu::ComputePipeline,
    decode_rdp_color_cov_pipeline: wgpu::ComputePipeline,
    decode_tex_pipeline: wgpu::ComputePipeline,
    filter_dither_aa_pipeline: wgpu::ComputePipeline,
    filter_divot_pipeline: wgpu::ComputePipeline,
    resample_buf_pipeline: wgpu::ComputePipeline,
    resample_tex_pipeline: wgpu::ComputePipeline,
    planes: Option<PooledPlaneResources>,
    plane_generation: u64,
    output: Option<PooledOutputResources>,
    output_plane_generation: u64,
    cpu_upload: Option<PooledCpuUploadResources>,
    cpu_rdram_scratch: Vec<u8>,
    cpu_cov_bytes_scratch: Vec<u8>,
    resident_output_pool: Vec<Arc<crate::GpuComposedImage>>,
    sync_wait_total: u64,
}

impl GpuViScanoutPass {
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn new(device: wgpu::Device, queue: wgpu::Queue) -> Self {
        Self::new_with_token(device, crate::GpuDeviceToken::mint(), queue)
    }

    pub(crate) fn new_with_token(
        device: wgpu::Device,
        device_token: crate::GpuDeviceToken,
        queue: wgpu::Queue,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fn64-vi-scanout-wgsl"),
            source: wgpu::ShaderSource::Wgsl(VI_SCANOUT_WGSL.into()),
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

        let uniform_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-vi-scanout-uniform-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(UNIFORM_BYTES),
                },
                count: None,
            }],
        });
        let decode_rdram_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-vi-scanout-decode-rdram-bgl"),
            entries: &[
                storage_entry(0, true),
                storage_entry(1, true),
                storage_entry(2, false),
                storage_entry(3, false),
            ],
        });
        let decode_tex_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-vi-scanout-decode-tex-bgl"),
            entries: &[
                storage_entry(2, false),
                storage_entry(3, false),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let filter_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-vi-scanout-filter-bgl"),
            entries: &[
                storage_entry(5, true),
                storage_entry(6, true),
                storage_entry(7, false),
            ],
        });
        let resample_buf_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-vi-scanout-resample-buf-bgl"),
            entries: &[storage_entry(5, true), storage_entry(7, false)],
        });
        let resample_tex_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-vi-scanout-resample-tex-bgl"),
            entries: &[
                storage_entry(5, true),
                wgpu::BindGroupLayoutEntry {
                    binding: 8,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
            ],
        });

        let make_pipeline = |label, entry, group1: &wgpu::BindGroupLayout| {
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &[Some(&uniform_bgl), Some(group1)],
                immediate_size: 0,
            });
            device.recorded_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(&layout),
                module: &shader,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };

        let decode_rdram_pipeline =
            make_pipeline("fn64-vi-decode-rdram", "decode_packed_rdram", &decode_rdram_bgl);
        let decode_rdp_color_cov_pipeline = make_pipeline(
            "fn64-vi-decode-rdp-color-cov",
            "decode_rdp_color_cov",
            &decode_rdram_bgl,
        );
        let decode_tex_pipeline =
            make_pipeline("fn64-vi-decode-rgba8-tex", "decode_rgba8_texture", &decode_tex_bgl);
        let filter_dither_aa_pipeline =
            make_pipeline("fn64-vi-filter-dither-aa", "filter_dither_and_aa", &filter_bgl);
        let filter_divot_pipeline =
            make_pipeline("fn64-vi-filter-divot", "filter_divot", &filter_bgl);
        let resample_buf_pipeline =
            make_pipeline("fn64-vi-resample-buf", "resample_to_buffer", &resample_buf_bgl);
        let resample_tex_pipeline =
            make_pipeline("fn64-vi-resample-tex", "resample_to_texture", &resample_tex_bgl);

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-vi-scanout-uniforms"),
            size: UNIFORM_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-vi-scanout-uniform-bg"),
            layout: &uniform_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            }],
        });
        let dummy_cov_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-vi-scanout-dummy-cov"),
            size: 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Self {
            device,
            device_token,
            queue,
            uniform_buf,
            uniform_bg,
            dummy_cov_buf,
            decode_rdram_bgl,
            decode_tex_bgl,
            filter_bgl,
            resample_buf_bgl,
            resample_tex_bgl,
            decode_rdram_pipeline,
            decode_rdp_color_cov_pipeline,
            decode_tex_pipeline,
            filter_dither_aa_pipeline,
            filter_divot_pipeline,
            resample_buf_pipeline,
            resample_tex_pipeline,
            planes: None,
            plane_generation: 0,
            output: None,
            output_plane_generation: 0,
            cpu_upload: None,
            cpu_rdram_scratch: Vec::new(),
            cpu_cov_bytes_scratch: Vec::new(),
            resident_output_pool: Vec::new(),
            sync_wait_total: 0,
        }
    }

    fn acquire_resident_output(&mut self, dims: ViDimensions) -> Arc<crate::GpuComposedImage> {
        let (width, height) = (dims.width(), dims.height());
        if let Some(existing) = self.resident_output_pool.iter().find(|img| {
            Arc::strong_count(img) == 1
                && img.texture().width() == width
                && img.texture().height() == height
        }) {
            return Arc::clone(existing);
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64-vi-scanout-resident-output"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let image = Arc::new(crate::GpuComposedImage::from_parts(
            texture,
            self.device.clone(),
            self.device_token,
            self.queue.clone(),
            READBACK_TIMEOUT,
        ));
        self.resident_output_pool
            .retain(|img| img.texture().width() == width && img.texture().height() == height);
        if self.resident_output_pool.len() < RESIDENT_TEXTURE_POOL_SLOTS {
            self.resident_output_pool.push(Arc::clone(&image));
        }
        image
    }

    /// Execute a zero-readback GPU VI scanout into a pooled `Rgba8Unorm`
    /// [`crate::GpuComposedImage`] with **0** `device.poll(Wait)` stalls.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn scan_out_to_resident_image(
        &mut self,
        request: ViScanoutRequest<'_>,
    ) -> Result<(Arc<crate::GpuComposedImage>, ViScanoutReceipt), RenderError> {
        self.scan_out_visible_to_resident_image(request, None)
    }

    /// [`Self::scan_out_to_resident_image`] with every output column outside
    /// `visible` black.
    pub(crate) fn scan_out_visible_to_resident_image(
        &mut self,
        request: ViScanoutRequest<'_>,
        visible: Option<std::ops::Range<u32>>,
    ) -> Result<(Arc<crate::GpuComposedImage>, ViScanoutReceipt), RenderError> {
        let image = self.acquire_resident_output(request.output_dimensions);
        let view = image
            .texture()
            .create_view(&wgpu::TextureViewDescriptor::default());
        let target = PresentTarget::GpuTexture {
            view: &view,
            dimensions: request.output_dimensions,
        };
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-vi-scanout-resident-encoder"),
            });
        let copied_to_staging = self.encode_into_encoder(&mut encoder, &request, &target)?;
        debug_assert!(!copied_to_staging);
        self.queue.submit([encoder.finish()]);
        if let Some(visible) = visible {
            let (width, height) = (image.texture().width(), image.texture().height());
            for columns in [0..visible.start, visible.end..width] {
                if columns.is_empty() {
                    continue;
                }
                let band = columns.end - columns.start;
                #[cfg(feature = "field-costs")]
                let _upload = fn64_runtime::field_costs::upload((band * height * 4) as usize);
                self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        origin: wgpu::Origin3d {
                            x: columns.start,
                            y: 0,
                            z: 0,
                        },
                        ..image.texture().as_image_copy()
                    },
                    &[0, 0, 0, 255].repeat((band * height) as usize),
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(band * 4),
                        rows_per_image: None,
                    },
                    wgpu::Extent3d {
                        width: band,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
            }
            // Queued writes land with the next submission; a reader's own
            // submission may come from another thread, so flush them here.
            self.queue.submit([]);
        }
        Ok((
            image,
            ViScanoutReceipt {
                output_dimensions: request.output_dimensions,
                backend: ViScanoutBackendKind::GpuZeroReadback,
                sync_wait_count: 0,
            },
        ))
    }

    /// Total synchronous `device.poll(Wait)` calls issued by this pass.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) const fn sync_wait_total(&self) -> u64 {
        self.sync_wait_total
    }

    fn ensure_planes(&mut self, src_pixels: usize) {
        if self
            .planes
            .as_ref()
            .is_some_and(|p| p.pixel_capacity >= src_pixels)
        {
            return;
        }
        let capacity = src_pixels.max(64).next_power_of_two();
        let bytes = (capacity as u64) * 4;
        let plane_a = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-vi-scanout-plane-a"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let plane_b = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-vi-scanout-plane-b"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let cov_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-vi-scanout-cov"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let filter_a_to_b_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-vi-filter-a-to-b"),
            layout: &self.filter_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: plane_a.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: cov_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: plane_b.as_entire_binding(),
                },
            ],
        });
        let filter_b_to_a_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-vi-filter-b-to-a"),
            layout: &self.filter_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: plane_b.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: cov_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: plane_a.as_entire_binding(),
                },
            ],
        });
        self.plane_generation += 1;
        self.planes = Some(PooledPlaneResources {
            pixel_capacity: capacity,
            plane_a,
            plane_b,
            cov_buf,
            filter_a_to_b_bg,
            filter_b_to_a_bg,
        });
    }

    fn ensure_output_buffers(&mut self, dst_pixels: usize) {
        let needs_alloc = self.output.as_ref().is_none_or(|o| {
            o.pixel_capacity < dst_pixels || self.output_plane_generation != self.plane_generation
        });
        if !needs_alloc {
            return;
        }
        let capacity = dst_pixels.max(64).next_power_of_two();
        let bytes = (capacity as u64) * 4;
        let output_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-vi-scanout-output"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let staging_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-vi-scanout-staging"),
            size: bytes,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let planes = self.planes.as_ref().expect("planes ensured before output");
        let resample_a_to_out_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-vi-resample-a-to-out"),
            layout: &self.resample_buf_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: planes.plane_a.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: output_buf.as_entire_binding(),
                },
            ],
        });
        let resample_b_to_out_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-vi-resample-b-to-out"),
            layout: &self.resample_buf_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: planes.plane_b.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: output_buf.as_entire_binding(),
                },
            ],
        });
        self.output_plane_generation = self.plane_generation;
        self.output = Some(PooledOutputResources {
            pixel_capacity: capacity,
            output_buf,
            staging_buf,
            resample_a_to_out_bg,
            resample_b_to_out_bg,
        });
    }

    fn ensure_cpu_upload_buffers(&mut self, rdram_bytes: usize, src_pixels: usize) {
        let needs_alloc = self.cpu_upload.as_ref().is_none_or(|u| {
            u.rdram_byte_capacity < rdram_bytes
                || u.cov_pixel_capacity < src_pixels
                || u.plane_generation != self.plane_generation
        });
        if !needs_alloc {
            return;
        }
        let rdram_cap = rdram_bytes.max(64).next_power_of_two();
        let cov_cap = src_pixels.max(64).next_power_of_two();
        let rdram_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-vi-scanout-cpu-rdram-upload"),
            size: rdram_cap as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let cov_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-vi-scanout-cpu-cov-upload"),
            size: (cov_cap as u64) * 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let planes = self.planes.as_ref().expect("planes ensured before upload");
        let decode_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-vi-decode-cpu-upload-bg"),
            layout: &self.decode_rdram_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: rdram_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: cov_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: planes.plane_a.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: planes.cov_buf.as_entire_binding(),
                },
            ],
        });
        self.cpu_upload = Some(PooledCpuUploadResources {
            rdram_byte_capacity: rdram_cap,
            cov_pixel_capacity: cov_cap,
            rdram_buf,
            cov_buf,
            decode_bg,
            plane_generation: self.plane_generation,
        });
    }

    /// Encode all VI scanout compute passes directly into an existing
    /// [`wgpu::CommandEncoder`] without submitting or polling.
    ///
    /// **Single-scanout-per-submit invariant:** this pass writes its pooled
    /// `uniform_buf` (and CPU upload scratch buffers, when used) via
    /// `queue.write_buffer`, which executes prior to the next `queue.submit`.
    /// Callers must submit the encoder before encoding a second scanout with
    /// the same [`GpuViScanoutPass`] instance.
    ///
    /// Returns `true` if the final output was written to the pooled `output_buf`
    /// (for CPU readback), or `false` if it was written directly into a
    /// zero-readback `PresentTarget::GpuTexture`.
    pub(crate) fn encode_into_encoder(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        request: &ViScanoutRequest<'_>,
        target: &PresentTarget<'_>,
    ) -> Result<bool, RenderError> {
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
        let (src_dims, format, origin_offset_bytes, has_external_cov) = match &request.source {
            ViScanoutSource::Cpu(slice) => {
                let geom = slice.geometry();
                let (hull_start, hull_end) = geom.storage_hull();
                let hull_len = hull_end - hull_start;
                let src_pixels = slice.source_dimensions.pixel_count();
                self.ensure_planes(src_pixels);
                self.ensure_cpu_upload_buffers(hull_len, src_pixels);
                #[cfg(feature = "field-costs")]
                let stage =
                    fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::Stage);
                slice
                    .memory
                    .copy_storage_range(hull_start, hull_len, &mut self.cpu_rdram_scratch);
                #[cfg(feature = "field-costs")]
                drop(stage);
                let upload = self
                    .cpu_upload
                    .as_ref()
                    .expect("cpu upload buffers just ensured");
                #[cfg(feature = "field-costs")]
                let _upload = fn64_runtime::field_costs::upload(self.cpu_rdram_scratch.len());
                self.queue
                    .write_buffer(&upload.rdram_buf, 0, &self.cpu_rdram_scratch);

                #[cfg(feature = "field-costs")]
                drop(_upload);
                let has_cov =
                    slice.format == ViPixelFormat::Rgba16 && slice.hidden_coverage.is_some();
                if has_cov {
                    #[cfg(feature = "field-costs")]
                    let packing = fn64_runtime::field_costs::picture(
                        fn64_runtime::field_costs::Picture::CoveragePack,
                    );
                    let hidden = slice.hidden_coverage.expect("checked above");
                    self.cpu_cov_bytes_scratch.clear();
                    self.cpu_cov_bytes_scratch.reserve(src_pixels * 4);
                    let stride = slice.stride.pixels() as u64;
                    let origin = slice.origin.byte_offset() as u64;
                    for y in 0..slice.source_dimensions.height() as u64 {
                        for x in 0..stride {
                            let logical = (origin + (y * stride + x) * 2) as u32;
                            let addr = fn64_runtime::RdramAddr::from_offset(logical);
                            let visible = slice.memory.read_u16(addr);
                            let cov = u32::from(hidden.rgba16_coverage(logical, visible).count());
                            self.cpu_cov_bytes_scratch
                                .extend_from_slice(&cov.to_le_bytes());
                        }
                    }
                    #[cfg(feature = "field-costs")]
                    drop(packing);
                    #[cfg(feature = "field-costs")]
                    let _upload =
                        fn64_runtime::field_costs::upload(self.cpu_cov_bytes_scratch.len());
                    self.queue
                        .write_buffer(&upload.cov_buf, 0, &self.cpu_cov_bytes_scratch);
                }
                let origin_offset = (slice.origin.byte_offset() as usize - hull_start) as u32;
                (slice.source_dimensions, slice.format, origin_offset, has_cov)
            }
            ViScanoutSource::Gpu(handle) => {
                let src_pixels = handle.source_dimensions().pixel_count();
                self.ensure_planes(src_pixels);
                let (origin_offset, has_cov) = match handle.backing() {
                    GpuFramebufferBacking::Rgba8Texture { .. } => (0, false),
                    GpuFramebufferBacking::PackedRdramBuffer {
                        origin_offset,
                        coverage,
                        ..
                    } => (origin_offset.byte_offset(), coverage.is_some()),
                    GpuFramebufferBacking::RdpColorCovBuffer { pixel_offset, .. } => {
                        (pixel_offset.get(), false)
                    }
                };
                (
                    handle.source_dimensions(),
                    handle.format(),
                    origin_offset,
                    has_cov,
                )
            }
        };

        let dst_dims = request.output_dimensions;
        let to_buffer = match target {
            PresentTarget::CpuRgba8(_) => {
                self.ensure_output_buffers(dst_dims.pixel_count());
                true
            }
            PresentTarget::GpuTexture { dimensions, .. } => {
                if *dimensions != dst_dims {
                    return Err(RenderError::Backend {
                        backend: "render-wgpu-vi-scanout",
                        reason: format!(
                            "PresentTarget::GpuTexture dimensions {}x{} do not match VI output {}x{}",
                            dimensions.width(),
                            dimensions.height(),
                            dst_dims.width(),
                            dst_dims.height(),
                        ),
                    });
                }
                false
            }
        };

        let uniforms = ViScanoutUniformWords::encode(
            src_dims,
            dst_dims,
            format,
            request.filters,
            origin_offset_bytes,
            has_external_cov,
        );
        #[cfg(feature = "field-costs")]
        let _upload = fn64_runtime::field_costs::upload(uniforms.as_bytes().len());
        self.queue
            .write_buffer(&self.uniform_buf, 0, &uniforms.as_bytes());

        #[cfg(feature = "field-costs")]
        drop(_upload);
        let src_wg_x = src_dims.width().div_ceil(8);
        let src_wg_y = src_dims.height().div_ceil(8);
        let dst_wg_x = dst_dims.width().div_ceil(8);
        let dst_wg_y = dst_dims.height().div_ceil(8);

        let planes = self.planes.as_ref().expect("planes ensured");

        // Stage 1: Decode source -> plane_a + cov_buf
        match &request.source {
            ViScanoutSource::Cpu(_) => {
                let upload = self.cpu_upload.as_ref().expect("cpu upload ensured");
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("fn64-vi-decode-cpu-rdram"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&self.decode_rdram_pipeline);
                pass.set_bind_group(0, &self.uniform_bg, &[]);
                pass.set_bind_group(1, &upload.decode_bg, &[]);
                pass.dispatch_workgroups(src_wg_x, src_wg_y, 1);
            }
            ViScanoutSource::Gpu(handle) => match handle.backing() {
                GpuFramebufferBacking::Rgba8Texture { view } => {
                    let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("fn64-vi-decode-gpu-tex-bg"),
                        layout: &self.decode_tex_bgl,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 4,
                                resource: wgpu::BindingResource::TextureView(view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: planes.plane_a.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: planes.cov_buf.as_entire_binding(),
                            },
                        ],
                    });
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("fn64-vi-decode-gpu-tex"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&self.decode_tex_pipeline);
                    pass.set_bind_group(0, &self.uniform_bg, &[]);
                    pass.set_bind_group(1, &bg, &[]);
                    pass.dispatch_workgroups(src_wg_x, src_wg_y, 1);
                }
                GpuFramebufferBacking::PackedRdramBuffer {
                    buffer, coverage, ..
                } => {
                    let cov_res = coverage
                        .unwrap_or(&self.dummy_cov_buf)
                        .as_entire_binding();
                    let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("fn64-vi-decode-gpu-rdram-bg"),
                        layout: &self.decode_rdram_bgl,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: buffer.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: cov_res,
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: planes.plane_a.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: planes.cov_buf.as_entire_binding(),
                            },
                        ],
                    });
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("fn64-vi-decode-gpu-rdram"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&self.decode_rdram_pipeline);
                    pass.set_bind_group(0, &self.uniform_bg, &[]);
                    pass.set_bind_group(1, &bg, &[]);
                    pass.dispatch_workgroups(src_wg_x, src_wg_y, 1);
                }
                GpuFramebufferBacking::RdpColorCovBuffer { buffer, .. } => {
                    let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("fn64-vi-decode-rdp-color-cov-bg"),
                        layout: &self.decode_rdram_bgl,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: buffer.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: self.dummy_cov_buf.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: planes.plane_a.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: planes.cov_buf.as_entire_binding(),
                            },
                        ],
                    });
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("fn64-vi-decode-rdp-color-cov"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&self.decode_rdp_color_cov_pipeline);
                    pass.set_bind_group(0, &self.uniform_bg, &[]);
                    pass.set_bind_group(1, &bg, &[]);
                    pass.dispatch_workgroups(src_wg_x, src_wg_y, 1);
                }
            },
        }

        // Stage 2: Dither restore + silhouette AA (only when enabled & not deblur)
        let run_dither_or_aa = !request.filters.deblur().is_crisp()
            && (request.filters.dither_restore() == ViDitherRestore::Enabled
                || request.filters.silhouette_aa() != ViSilhouetteAa::Disabled);
        let run_divot = !request.filters.deblur().is_crisp()
            && request.filters.divot() == ViDivotFilter::Enabled;

        // Track which plane (`true` = plane_a, `false` = plane_b) holds the latest filtered pixels.
        let mut current_in_plane_a = true;
        if run_dither_or_aa {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fn64-vi-filter-dither-aa"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.filter_dither_aa_pipeline);
            pass.set_bind_group(0, &self.uniform_bg, &[]);
            pass.set_bind_group(1, &planes.filter_a_to_b_bg, &[]);
            pass.dispatch_workgroups(src_wg_x, src_wg_y, 1);
            current_in_plane_a = false;
        }

        // Stage 3: Divot median (ping-pong between plane_a and plane_b)
        if run_divot {
            let bg = if current_in_plane_a {
                &planes.filter_a_to_b_bg
            } else {
                &planes.filter_b_to_a_bg
            };
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fn64-vi-filter-divot"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.filter_divot_pipeline);
            pass.set_bind_group(0, &self.uniform_bg, &[]);
            pass.set_bind_group(1, bg, &[]);
            pass.dispatch_workgroups(src_wg_x, src_wg_y, 1);
            current_in_plane_a = !current_in_plane_a;
        }

        // Stage 4: Resample + gamma + gamma dither -> output buffer or zero-readback GPU texture
        match target {
            PresentTarget::CpuRgba8(_) => {
                let output = self.output.as_ref().expect("output buffers ensured");
                let bg = if current_in_plane_a {
                    &output.resample_a_to_out_bg
                } else {
                    &output.resample_b_to_out_bg
                };
                {
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("fn64-vi-resample-to-buf"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&self.resample_buf_pipeline);
                    pass.set_bind_group(0, &self.uniform_bg, &[]);
                    pass.set_bind_group(1, bg, &[]);
                    pass.dispatch_workgroups(dst_wg_x, dst_wg_y, 1);
                }

                let copy_bytes = dst_dims.rgba8_byte_len() as u64;
                encoder.copy_buffer_to_buffer(
                    &output.output_buf,
                    0,
                    &output.staging_buf,
                    0,
                    copy_bytes,
                );
            }
            PresentTarget::GpuTexture { view, .. } => {
                let src_plane = if current_in_plane_a {
                    &planes.plane_a
                } else {
                    &planes.plane_b
                };
                let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("fn64-vi-resample-to-tex-bg"),
                    layout: &self.resample_tex_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 5,
                            resource: src_plane.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 8,
                            resource: wgpu::BindingResource::TextureView(view),
                        },
                    ],
                });
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("fn64-vi-resample-to-tex"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&self.resample_tex_pipeline);
                pass.set_bind_group(0, &self.uniform_bg, &[]);
                pass.set_bind_group(1, &bg, &[]);
                pass.dispatch_workgroups(dst_wg_x, dst_wg_y, 1);
            }
        }

        Ok(to_buffer)
    }
}

impl ViScanoutPass for GpuViScanoutPass {
    fn execute(
        &mut self,
        request: ViScanoutRequest<'_>,
        mut target: PresentTarget<'_>,
    ) -> Result<ViScanoutReceipt, RenderError> {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-vi-scanout-encoder"),
            });
        let copied_to_staging = self.encode_into_encoder(&mut encoder, &request, &target)?;
        self.queue.submit([encoder.finish()]);

        if !copied_to_staging {
            // Zero-readback GPU-resident path: 0 synchronous polls!
            return Ok(ViScanoutReceipt {
                output_dimensions: request.output_dimensions,
                backend: ViScanoutBackendKind::GpuZeroReadback,
                sync_wait_count: 0,
            });
        }

        let out_buf = match &mut target {
            PresentTarget::CpuRgba8(buf) => buf,
            PresentTarget::GpuTexture { .. } => {
                unreachable!("copied_to_staging is only true for PresentTarget::CpuRgba8")
            }
        };
        let copy_bytes = request.output_dimensions.rgba8_byte_len() as u64;
        let staging = self
            .output
            .as_ref()
            .expect("output staging buffer ensured")
            .staging_buf
            .clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let slice = staging.slice(..copy_bytes);
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.try_send(res);
        });
        self.sync_wait_total += 1;
        let read_result: Result<(), RenderError> = (|| {
            #[cfg(feature = "field-costs")]
            let waiting =
                fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::GpuWait);
            self.device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(READBACK_TIMEOUT),
                })
                .map_err(|err| RenderError::Backend {
                    backend: "render-wgpu-vi-scanout",
                    reason: format!("GPU VI scanout readback poll failed: {err}"),
                })?;
            rx.recv_timeout(READBACK_TIMEOUT)
                .map_err(|_| RenderError::Backend {
                    backend: "render-wgpu-vi-scanout",
                    reason: "GPU VI scanout readback map callback timed out".to_string(),
                })?
                .map_err(|err| RenderError::Backend {
                    backend: "render-wgpu-vi-scanout",
                    reason: format!("GPU VI scanout readback map failed: {err}"),
                })?;
            #[cfg(feature = "field-costs")]
            drop(waiting);
            let mapped = slice.get_mapped_range().map_err(|err| RenderError::Backend {
                backend: "render-wgpu-vi-scanout",
                reason: format!("GPU VI scanout mapped range failed: {err}"),
            })?;
            #[cfg(feature = "field-costs")]
            let _cost =
                fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::Stage);
            out_buf.clear();
            out_buf.extend_from_slice(&mapped);
            drop(mapped);
            staging.unmap();
            Ok(())
        })();
        if let Err(err) = read_result {
            // Drop the pooled staging buffer on error so a still-mapped or
            // pending buffer cannot poison a subsequent scanout call.
            staging.unmap();
            self.output = None;
            return Err(err);
        }

        Ok(ViScanoutReceipt {
            output_dimensions: request.output_dimensions,
            backend: ViScanoutBackendKind::GpuWithReadback,
            sync_wait_count: 1,
        })
    }
}

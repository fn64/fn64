use super::device::create_triangle_pipelines;
use super::fixture_upload::FixtureLayout;
use super::hd_textures::HdTextureGpuCache;
use super::params::validate_triangle_extent;
use super::readback::{map_and_read, POLL_TIMEOUT};
use super::submit::{FixturePipelineKind, FixtureRunTargets};
use super::{
    PresentationRaster, PresentationStatusFailure, TriangleFixture, TrianglePipelineError,
    TrianglePipelineRenderer, TriangleTargetExtent, COLOR_FORMAT, DEPTH_FORMAT,
};
use crate::shader_manifest::{
    presentation_triangle_fragment_wgsl, PRESENTATION_MSAA_SEED_WGSL, TRIANGLE_PIPELINE_VERTEX_WGSL,
};
use crate::targets::ColorTargetKey;
use crate::texture_pack::TexturePackControl;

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
/// of same-sized presentation rasters allocates no textures.
pub(super) struct RetainedSpanTargets {
    extent: TriangleTargetExtent,
    color: wgpu::Texture,
    depth: wgpu::Texture,
}

/// Presentation-raster resources retained for one `(extent, msaa)` pair:
/// optional 4× multisampled color/depth attachments, sample-matched status
/// attachment, the framebuffer-read snapshot, and the four-byte status reduction.
pub(super) struct PresentationRasterResources {
    extent: TriangleTargetExtent,
    msaa: crate::PresentationMsaa,
    color_view: Option<wgpu::TextureView>,
    depth_view: Option<wgpu::TextureView>,
    status_view: wgpu::TextureView,
    snapshot: wgpu::Buffer,
    first_failure: wgpu::Buffer,
    first_failure_readback: wgpu::Buffer,
    reduce_bind_group: wgpu::BindGroup,
}

/// 4× multisampled and 1× single-sample presentation triangle variants, the
/// presentation-only `@group(1)` HD texture cache, and the pass that
/// replicates a single-sample seed into every 4× sample.
pub(super) struct PresentationPipelines {
    pub(super) triangles_4x: [wgpu::RenderPipeline; 4],
    pub(super) triangles_1x: [wgpu::RenderPipeline; 4],
    pub(super) hd_textures: HdTextureGpuCache,
    seed: wgpu::RenderPipeline,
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
                let depth = self.triangle_attachment(extent, DEPTH_FORMAT, false);
                self.retained_span_targets = Some(RetainedSpanTargets {
                    extent,
                    color: color.clone(),
                    depth: depth.clone(),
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

    pub(crate) fn reset_geometry_span(&mut self) {
        self.geometry_span = None;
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
        self.draw_presentation_resident_with_options(
            fixtures,
            crate::PresentationMsaa::X4,
            None,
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
        self.draw_presentation_resident_with_options(fixtures, msaa, None, append)
    }

    pub(crate) fn draw_presentation_resident_with_options(
        &mut self,
        fixtures: &[TriangleFixture],
        msaa: crate::PresentationMsaa,
        texture_pack: Option<&TexturePackControl>,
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
        self.fixture_upload
            .upload(&layout, &self.gpu, fixtures, padded_bytes_per_row / 4, true);
        self.ensure_presentation_resources(extent, msaa, padded_bytes_per_row);
        let hd_bind_groups: Vec<wgpu::BindGroup> = {
            let hd_cache = &mut self
                .presentation_pipelines
                .as_mut()
                .expect("presentation pipelines were just ensured")
                .hd_textures;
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
                    )
                })
                .collect()
        };
        let resources = self
            .presentation_resources
            .as_ref()
            .expect("presentation resources were just ensured");
        let (
            multisample_view,
            msaa_depth_view,
            status_view,
            snapshot,
            first_failure,
            first_failure_readback,
            reduce_bind_group,
        ) = (
            resources.color_view.clone(),
            resources.depth_view.clone(),
            resources.status_view.clone(),
            resources.snapshot.clone(),
            resources.first_failure.clone(),
            resources.first_failure_readback.clone(),
            resources.reduce_bind_group.clone(),
        );
        let color_view = color_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let span_depth_view =
            span_depth_texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.gpu
            .queue
            .write_buffer(&first_failure, 0, &PRESENTATION_STATUS_ALL_OK.to_le_bytes());
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-presentation-raster"),
            });
        if want_msaa {
            let msaa_color = multisample_view
                .as_ref()
                .expect("4x MSAA presentation resources include color view");
            let msaa_depth = msaa_depth_view
                .as_ref()
                .expect("4x MSAA presentation resources include depth view");
            if !seeded {
                self.encode_presentation_seed(&mut encoder, &color_view, msaa_color);
            }
            let _bind_groups = self.encode_fixture_runs(
                &mut encoder,
                fixtures,
                &layout,
                FixtureRunTargets {
                    color_texture: &color_texture,
                    color_view: msaa_color,
                    resolve_view: Some(&color_view),
                    depth_view: msaa_depth,
                    status_view: &status_view,
                    pipeline_kind: FixturePipelineKind::Presentation4x,
                    hd_bind_groups: Some(&hd_bind_groups),
                    snapshot: Some(&snapshot),
                    padded_bytes_per_row,
                    clear_color: false,
                    clear_depth: !retained_depth,
                },
            );
        } else {
            self.encode_pending_span_clear(&mut encoder, &color_view);
            let _bind_groups = self.encode_fixture_runs(
                &mut encoder,
                fixtures,
                &layout,
                FixtureRunTargets {
                    color_texture: &color_texture,
                    color_view: &color_view,
                    resolve_view: None,
                    depth_view: &span_depth_view,
                    status_view: &status_view,
                    pipeline_kind: FixturePipelineKind::Presentation1x,
                    hd_bind_groups: Some(&hd_bind_groups),
                    snapshot: Some(&snapshot),
                    padded_bytes_per_row,
                    clear_color: false,
                    clear_depth: !retained_depth,
                },
            );
        }
        {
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
        encoder.copy_buffer_to_buffer(&first_failure, 0, &first_failure_readback, 0, 4);
        append(&mut encoder, &color_texture);
        let submission = self.gpu.queue.submit([encoder.finish()]);
        if let Some(span) = &mut self.geometry_span {
            span.draws += fixtures.len();
            span.presentation = true;
            span.multisampled = want_msaa;
        }
        self.gpu
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(POLL_TIMEOUT),
            })
            .map_err(|error| TrianglePipelineError::ExactSubmissionWait(error.to_string()))?;
        let packed = map_and_read(&self.gpu.device, &first_failure_readback)?;
        if let Some(poisoned) = self.poisoned() {
            return Err(poisoned);
        }
        let packed = u32::from_le_bytes(packed[..4].try_into().expect("four status bytes"));
        Ok(PresentationRaster {
            color: color_texture,
            first_failure: (packed != PRESENTATION_STATUS_ALL_OK).then(|| {
                PresentationStatusFailure {
                    pixel: (packed >> 8) as usize,
                    status: packed & 0xff,
                }
            }),
        })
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
        let vertex_shader = self
            .gpu
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64-presentation-triangle-vertex"),
                source: wgpu::ShaderSource::Wgsl(
                    centroid_varyings(TRIANGLE_PIPELINE_VERTEX_WGSL).into(),
                ),
            });
        let fragment_shader = self
            .gpu
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64-presentation-triangle-fragment"),
                source: wgpu::ShaderSource::Wgsl(
                    centroid_varyings(&presentation_triangle_fragment_wgsl()).into(),
                ),
            });
        let triangles_4x = create_triangle_pipelines(
            &self.gpu.device,
            &presentation_pipeline_layout,
            &vertex_shader,
            &fragment_shader,
            PRESENTATION_SAMPLE_COUNT,
            PRESENTATION_STATUS_FORMAT,
        );
        let triangles_1x = create_triangle_pipelines(
            &self.gpu.device,
            &presentation_pipeline_layout,
            &vertex_shader,
            &fragment_shader,
            1,
            PRESENTATION_STATUS_FORMAT,
        );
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
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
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
            triangles_4x,
            triangles_1x,
            hd_textures,
            seed,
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
        let bind_group = self
            .gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("fn64-presentation-multisample-seed"),
                layout: &seed.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(color_view),
                }],
            });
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
    ) {
        if self.presentation_pipelines.is_none() {
            self.presentation_pipelines = Some(self.create_presentation_pipelines());
        }
        if self
            .presentation_resources
            .as_ref()
            .is_some_and(|resources| resources.extent == extent && resources.msaa == msaa)
        {
            return;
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
        let (color_view, depth_view) = if msaa == crate::PresentationMsaa::X4 {
            (
                Some(make_attachment(
                    "fn64-presentation-multisample-color",
                    COLOR_FORMAT,
                    wgpu::TextureUsages::empty(),
                )),
                Some(make_attachment(
                    "fn64-presentation-multisample-depth",
                    DEPTH_FORMAT,
                    wgpu::TextureUsages::empty(),
                )),
            )
        } else {
            (None, None)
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
        self.presentation_resources = Some(PresentationRasterResources {
            extent,
            msaa,
            color_view,
            depth_view,
            status_view,
            snapshot,
            first_failure,
            first_failure_readback,
            reduce_bind_group,
        });
    }
}

use super::fixture_upload::FixtureLayout;
use super::readback::TriangleReadbackMode;
#[cfg(all(test, feature = "host-gpu-tests"))]
use super::{admitted_triangle_fixture, ResolvedFragmentBlendParams, TriangleRasterParams};
use super::{
    depth_pipeline_index, InFlightTriangleDraw, TriangleFixture, TrianglePipelineError,
    TrianglePipelineRenderer, TriangleTargetExtent,
};
use crate::device::pass_timing::{GpuPass, TimedEncoder};
#[cfg(all(test, feature = "host-gpu-tests"))]
use crate::state::{Color4, OtherMode, PrimColor};
#[cfg(all(test, feature = "host-gpu-tests"))]
use crate::tmem::{TileBindingParams, TmemGpuProjection};
#[cfg(all(test, feature = "host-gpu-tests"))]
use crate::CombineParams;
#[cfg(all(test, feature = "host-gpu-tests"))]
use fn64_render::NeutralTriangleVertex;

/// A draw reads destination color only inside its projected triangle. For
/// positive clip W, clipping cannot extend the projected vertex bounds.
pub(super) fn framebuffer_snapshot_bounds(fixture: &TriangleFixture) -> [u32; 4] {
    let TriangleTargetExtent { width, height } = fixture.extent;
    let whole = [0, 0, width, height];
    let params = fixture.raster_params;
    let mut min = [f32::INFINITY; 2];
    let mut max = [f32::NEG_INFINITY; 2];
    for vertex in &fixture.vertices {
        let [mut x, mut y, _, w] = vertex.position;
        if !w.is_normal() || w <= 0.0 {
            return whole;
        }
        if !fixture.is_rect {
            let [rx, ry] = params.resolution.map(|v| v * 0.5);
            x = (x - rx) / rx * w;
            y = (y - ry) / -ry * w;
        }
        let nx = (x * params.screen_scale[0] + params.screen_offset[0] * w) / w;
        let ny = (y * params.screen_scale[1] + params.screen_offset[1] * w) / w;
        let pixel = [
            (1.0 + nx) * (width as f32 * 0.5),
            (1.0 - ny) * (height as f32 * 0.5),
        ];
        for axis in 0..2 {
            if !pixel[axis].is_finite() {
                return whole;
            }
            min[axis] = min[axis].min(pixel[axis]);
            max[axis] = max[axis].max(pixel[axis]);
        }
    }
    // Pad one raster pixel for floating-point edge rounding, and align the
    // first byte of the copy to the same 256-byte boundary as each row.
    let align_x = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT / 4;
    let left = ((min[0].floor() - 1.0) as u32).min(width) / align_x * align_x;
    let top = ((min[1].floor() - 1.0) as u32).min(height);
    let right = ((max[0].ceil() + 1.0) as u32).min(width);
    let bottom = ((max[1].ceil() + 1.0) as u32).min(height);
    [
        left,
        top,
        right.saturating_sub(left),
        bottom.saturating_sub(top),
    ]
}

/// Framebuffer-blend Slice B: partitions `fixtures.len()` draws into maximal
/// contiguous runs, one render pass per run, such that every
/// framebuffer-color-reading fixture (where `reads_framebuffer_color[i]` is
/// `true`) is a singleton run of its own -- a framebuffer-color-reading
/// draw must snapshot the color attachment *after* every earlier-ordered
/// draw has landed and *before* its own draw runs, which is impossible
/// within an already-open pass. A run of only non-reading fixtures needs no
/// split (unaffected fixtures still cost one pass total, not one pass
/// each). Returns each run as a `(start, end)` index pair into `fixtures`
/// (`end` exclusive), in submission order. Pure and independently testable
/// without a device.
pub(super) fn split_fixture_runs(reads_framebuffer_color: &[bool]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut start = 0;
    while start < reads_framebuffer_color.len() {
        if reads_framebuffer_color[start] {
            runs.push((start, start + 1));
            start += 1;
            continue;
        }
        let mut end = start + 1;
        while end < reads_framebuffer_color.len() && !reads_framebuffer_color[end] {
            end += 1;
        }
        runs.push((start, end));
        start = end;
    }
    runs
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FixturePipelineKind {
    ExactSingleSample,
    Presentation1x,
    Presentation4x,
}

#[derive(Clone, Copy)]
pub(super) enum HdBindGroups<'a> {
    /// Every draw binds the same default dummy HD texture group once per pass.
    Shared(&'a wgpu::BindGroup),
    /// Per-draw HD texture override/dump bind groups (1:1 with `fixtures`).
    PerDraw(&'a [wgpu::BindGroup]),
}

pub(super) struct FixtureRunTargets<'a> {
    /// The single-sample color a framebuffer-reading draw snapshots.
    pub(super) color_texture: &'a wgpu::Texture,
    pub(super) color_view: &'a wgpu::TextureView,
    /// `Some` when `color_view` is the presentation multisample attachment;
    /// each pass then resolves it into `color_texture`.
    pub(super) resolve_view: Option<&'a wgpu::TextureView>,
    pub(super) depth_view: &'a wgpu::TextureView,
    pub(super) status_view: &'a wgpu::TextureView,
    pub(super) pipeline_kind: FixturePipelineKind,
    /// Presentation-only `@group(1)` HD texture override bind groups,
    /// `None` for exact single-sample guest draws.
    pub(super) hd_bind_groups: Option<HdBindGroups<'a>>,
    pub(super) snapshot: Option<&'a wgpu::Buffer>,
    pub(super) padded_bytes_per_row: u32,
    pub(super) clear_color: bool,
    pub(super) clear_depth: bool,
}

impl TrianglePipelineRenderer {
    pub(super) fn triangle_attachment(
        &self,
        extent: TriangleTargetExtent,
        format: wgpu::TextureFormat,
        upload: bool,
    ) -> wgpu::Texture {
        let mut usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC;
        if upload {
            usage |= wgpu::TextureUsages::COPY_DST;
        }
        self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64-triangle-attachment"),
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            view_formats: &[],
        })
    }

    /// Submits one fixed-fixture triangle draw (`draw(0..3, 0..1)`) into a
    /// fresh per-submission color+depth texture pair (matching M3.3c's
    /// per-submission buffer pattern, not a persistent swapchain -- port
    /// card §3 step 6), then reads back both the color and depth targets.
    /// Thin single-draw wrapper over [`Self::submit_triangles`]; see that
    /// method for the multi-draw-same-target shape a real depth-reject
    /// differential needs.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub fn submit_triangle(
        &mut self,
        fixture: TriangleFixture,
    ) -> Result<InFlightTriangleDraw<'_>, TrianglePipelineError> {
        self.submit_triangles(&[fixture])
    }

    /// Submits one triangle sourced from a real admitted raw-DPC plan
    /// (`raw_dpc::triangle_draw_data`'s `RetrievedTriangleDraw`, snapshotted
    /// at that triangle's own stream position) rather than a hand-built
    /// fixture: `vertices` are the plan's own decoded `NeutralTriangleVertex`
    /// triple, adapted field-by-field via [`neutral_vertex_to_raster_vertex`]
    /// (no arithmetic), and `combine_params` is the plan's own real
    /// `SetCombine` value, not a caller-supplied literal.
    ///
    /// `other_mode` feeds the vertex shader's still-unconsumed Z-override
    /// slice (this slice's vertex shader,
    /// `shaders/triangle_pipeline_vertex.wgsl`, still hardcodes
    /// `is_rect = false`/no Z-override -- module doc, `fixed_fixture_other_mode`
    /// -- a future slice that wires the Z-override branch into the vertex
    /// shader would read it here) and now also the real fragment-stage
    /// alpha-compare gate: `other_mode.alpha_compare()` selects
    /// `FragmentAlphaCompareParams::mode`, guaranteed `None` or `Threshold`
    /// because encoding 2 decodes as `None` and production refuses `Dither`
    /// upstream (`WgpuRawDpcExecutionError::AlphaCompareDither`) --
    /// the uniform encoder asserts that `Dither` cannot reach it.
    /// `blend_color` is the plan's own
    /// real `G_SETBLENDCOLOR` snapshot (`Some` only for `Threshold`, `None`
    /// for `None` mode -- see `RetrievedTriangleDraw::blend_color`'s doc).
    /// `raster_params`/`extent` are caller-supplied because they describe
    /// the render target/viewport, not RDP command state this card's
    /// admission mechanism carries.
    ///
    /// `resolution`/`screen_scale`/`screen_offset`/depth conversion happen
    /// inside the vertex shader itself, not here -- `vertices`' `position`
    /// stays raw RDP screen-pixel `x`/`y`/`z`/`w`, matching
    /// `triangle_pipeline_vertex.wgsl`'s own module doc.
    ///
    /// `other_mode.depth_compare_enabled()`/`depth_update_enabled()`
    /// (production depth-slice task card, `Z_CMP`/`Z_UPD` pipeline-variant
    /// depth gating) select this draw's precreated pipeline variant verbatim
    /// -- see [`depth_pipeline_index`]. `other_mode.depth_mode()` is not
    /// read here or anywhere in this module: every `DepthMode` value gets
    /// exactly the plain hardware `Less`/write-toggle behavior this slice
    /// implements, no mode-specific dispatch (nonclaims, module doc).
    ///
    /// `other_mode`'s six coverage bits (production coverage node 1) feed
    /// the real fragment-stage `cvg_dst`/coverage-alpha uniform verbatim --
    /// `Save`, and `Clamp`/`Wrap` with `image_read_enabled` set, panic here
    /// (via [`fragment_coverage_params_bytes`] in `submit_triangles`) rather
    /// than reach the GPU with a memory-coverage value this pipeline cannot
    /// honestly supply.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    #[allow(clippy::too_many_arguments)]
    pub fn submit_admitted_triangle(
        &mut self,
        vertices: [NeutralTriangleVertex; 3],
        other_mode: OtherMode,
        combine_params: CombineParams,
        raster_params: TriangleRasterParams,
        extent: TriangleTargetExtent,
        tmem: TmemGpuProjection,
        tile_binding: TileBindingParams,
        blend_color: Color4,
        env_color: Color4,
        prim_color: PrimColor,
        blend_params: ResolvedFragmentBlendParams,
        is_rect: bool,
    ) -> Result<InFlightTriangleDraw<'_>, TrianglePipelineError> {
        let fixture = admitted_triangle_fixture(
            vertices,
            other_mode,
            combine_params,
            raster_params,
            extent,
            tmem,
            tile_binding,
            blend_color,
            env_color,
            prim_color,
            blend_params,
            is_rect,
        );
        self.submit_triangle(fixture)
    }

    /// Submits one or more fixed-fixture triangle draws, in order, into ONE
    /// shared color+depth texture pair. An explicitly seeded geometry span
    /// loads its color on every submission and keeps depth across submissions.
    /// In the ordinary per-submission case the attachment clears once (`LoadOp::Clear`) before the first draw, then
    /// every subsequent draw in the same render pass uses `LoadOp::Load` on
    /// both attachments, so later draws' real GPU depth test competes
    /// against earlier draws' committed depth/color, not a fresh buffer.
    /// This is the shape port card §6's depth differential needs ("a second
    /// triangle drawn behind/in-front of the first") -- `submit_triangle`'s
    /// single-fixture call is a degenerate one-draw case of this method, not
    /// a separately-implemented path.
    ///
    /// # Panics
    /// If `fixtures` is empty (a caller bug, not a runtime/device condition
    /// -- there is no meaningful "submit nothing" draw).
    pub fn submit_triangles(
        &mut self,
        fixtures: &[TriangleFixture],
    ) -> Result<InFlightTriangleDraw<'_>, TrianglePipelineError> {
        self.submit_with_readback(fixtures, TriangleReadbackMode::Full)
    }

    /// Clear a uniformly seeded span before its first draw or framebuffer snapshot.
    pub(super) fn encode_pending_span_clear(
        &mut self,
        encoder: &mut TimedEncoder,
        color_view: &wgpu::TextureView,
    ) {
        let Some(clear) = self
            .geometry_span
            .as_mut()
            .and_then(|span| span.pending_clear.take())
        else {
            return;
        };
        let samples = encoder.timer.pass(GpuPass::SpanClear);
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fn64-triangle-pipeline-span-seed-clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: samples.render(),
            occlusion_query_set: None,
            multiview_mask: None,
        });
    }

    /// Encode every draw, in order, as maximal runs of render passes; each
    /// framebuffer-reading draw is a singleton run preceded by its snapshot.
    /// The returned bind groups must outlive `encoder.finish()`.
    pub(super) fn encode_fixture_runs(
        &mut self,
        encoder: &mut TimedEncoder,
        fixtures: &[TriangleFixture],
        layout: &FixtureLayout,
        targets: FixtureRunTargets<'_>,
    ) -> Vec<wgpu::BindGroup> {
        let reads_framebuffer_color: Vec<bool> = fixtures
            .iter()
            .map(|draw| draw.blend_params.reads_framebuffer_color)
            .collect();
        let runs = split_fixture_runs(&reads_framebuffer_color);
        let mut bind_groups: Vec<wgpu::BindGroup> = Vec::new();
        for (run_index, &(start, end)) in runs.iter().enumerate() {
            let run_reads_framebuffer_color = reads_framebuffer_color[start];
            let framebuffer_snapshot = if run_reads_framebuffer_color {
                // This run's one fixture reads framebuffer color: snapshot
                // the live color attachment (already
                // `RENDER_ATTACHMENT | COPY_SRC`) at `padded_bytes_per_row`
                // stride before opening this run's pass, so the shader
                // reads every earlier-ordered draw's committed output.
                let buffer = targets.snapshot.expect("reading draw requires a snapshot");
                let [x, y, width, height] = framebuffer_snapshot_bounds(&fixtures[start]);
                if width != 0 && height != 0 {
                    encoder.copy_texture_to_buffer(
                        wgpu::TexelCopyTextureInfo {
                            texture: targets.color_texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d { x, y, z: 0 },
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::TexelCopyBufferInfo {
                            buffer,
                            layout: wgpu::TexelCopyBufferLayout {
                                offset: u64::from(y) * u64::from(targets.padded_bytes_per_row)
                                    + u64::from(x) * 4,
                                bytes_per_row: Some(targets.padded_bytes_per_row),
                                rows_per_image: None,
                            },
                        },
                        wgpu::Extent3d {
                            width,
                            height,
                            depth_or_array_layers: 1,
                        },
                    );
                }
                Some(buffer)
            } else {
                None
            };

            for index in start..end {
                bind_groups.push(self.fixture_upload.bind_group(
                    index,
                    layout,
                    &self.gpu.device,
                    &self.bind_group_layout,
                    &self.framebuffer_color_dummy_buffer,
                    framebuffer_snapshot,
                ));
            }

            let is_first_run = run_index == 0;
            let load_op_color = if is_first_run && targets.clear_color {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            } else {
                wgpu::LoadOp::Load
            };
            let load_op_depth = if is_first_run && targets.clear_depth {
                wgpu::LoadOp::Clear(1.0)
            } else {
                wgpu::LoadOp::Load
            };
            match targets.pipeline_kind {
                FixturePipelineKind::Presentation4x => {
                    self.presentation_pipelines
                        .as_mut()
                        .expect("presentation resources build their pipelines")
                        .ensure_triangle_pipelines(&self.gpu.device, true);
                }
                FixturePipelineKind::Presentation1x => {
                    self.presentation_pipelines
                        .as_mut()
                        .expect("presentation resources build their pipelines")
                        .ensure_triangle_pipelines(&self.gpu.device, false);
                }
                FixturePipelineKind::ExactSingleSample => {}
            }
            let samples = encoder.timer.pass(GpuPass::TriangleRun);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("fn64-triangle-pipeline-pass"),
                color_attachments: &[
                    Some(wgpu::RenderPassColorAttachment {
                        view: targets.color_view,
                        resolve_target: targets.resolve_view,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: load_op_color,
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    // The status attachment's `LoadOp::Load` on every
                    // non-first run is load-bearing: `complete()`'s
                    // `status_readback` copies the status texture to the CPU
                    // exactly once, after every run's pass has ended, so a
                    // `LoadOp::Clear` here on any non-first run would
                    // silently discard every prior run's
                    // `tmem_sample_status` writes.
                    Some(wgpu::RenderPassColorAttachment {
                        view: targets.status_view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: if is_first_run {
                                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                            } else {
                                wgpu::LoadOp::Load
                            },
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                ],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: targets.depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: load_op_depth,
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: samples.render(),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let pipelines = match targets.pipeline_kind {
                FixturePipelineKind::Presentation4x => self
                    .presentation_pipelines
                    .as_ref()
                    .expect("presentation resources build their pipelines")
                    .triangle_pipelines(true),
                FixturePipelineKind::Presentation1x => self
                    .presentation_pipelines
                    .as_ref()
                    .expect("presentation resources build their pipelines")
                    .triangle_pipelines(false),
                FixturePipelineKind::ExactSingleSample => &self.pipelines,
            };
            if let Some(HdBindGroups::Shared(shared)) = targets.hd_bind_groups {
                pass.set_bind_group(1, shared, &[]);
            }
            for index in start..end {
                let fixture = &fixtures[index];
                let pipeline = depth_pipeline_index(
                    fixture.depth_compare_enabled,
                    fixture.depth_update_enabled,
                );
                pass.set_pipeline(&pipelines[pipeline]);
                pass.set_bind_group(0, &bind_groups[index], &[]);
                if let Some(HdBindGroups::PerDraw(hd_groups)) = targets.hd_bind_groups {
                    pass.set_bind_group(1, &hd_groups[index], &[]);
                }
                pass.set_vertex_buffer(0, self.fixture_upload.vertices(layout, index));
                pass.draw(0..3, 0..1);
            }
        }
        bind_groups
    }
}

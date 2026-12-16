//! Deterministic CPU reference implementation of [`RdpRasterBackend`].
//!
//! Executes validated [`RdpFillRectOp`], [`RdpTexRectOp`], and
//! [`RdpRawTriangleOp`] batches using the crate's existing reference-verified
//! `fill`, `tmem`, `combiner`, `depth_mode`, and `fragment` stages, serving as
//! the bit-exact pixel-diff oracle for [`super::gpu::GpuRdpRasterBackend`].

use std::collections::HashMap;

use crate::combiner::PreparedCombiner;
use crate::coverage::Coverage;
use crate::raw_dpc::triangle_span;
use crate::targets::fill::{decode_fill_cycle_pixel, FillPixelRectangle};
use crate::targets::fragment::{
    admitted_cycle_evaluation, require_resolved_two_cycle_memory_handoff, CombinerPrimitive,
    LodFractionSource, PreparedFragmentTerminal, TexrectCombinerEvaluation, TexrectExecutionError,
};
use crate::targets::raw_triangle::DepthCell;
use crate::targets::texrect::clip_texrect_extent_for_cycle;
use crate::targets::{ColorCoverageState, ColorTargetFormat, ColorTargetKey};
use crate::tmem::{
    PhysicalTmemState, PhysicalTmemStateIdentity, PointSampleCoordinates, PointSampleRequest,
    PreparedTextureSampler, TextureCoordinateS10_5, TmemByteSource, TmemFirstRowParity,
    TmemGpuProjection, TmemSnapshotIdentity,
};

use super::{
    materialize_depth_seed, validate_seed_bytes_and_coverage, BackendInstanceId,
    BatchSubmitFences, ColorDepthSurfaceHandle, DepthSeed, DepthSource, DepthToggle,
    RdpBatchDepthAttachment, RdpDrawBatch, RdpDrawCommand, RdpFillRectOp, RdpRasterBackend,
    RdpRasterError, RdpRawTriangleOp, RdpTexRectOp, ReadbackFence, SurfaceGeneration, SurfaceId,
    SurfaceReadback, SurfaceResidency, SurfaceSeed, TexturePerspective, ZBufferHandle, ZBufferId,
    ZBufferKey, ZBufferReadback, ZBufferReadbackFence,
};

struct ProjectionTmemSource<'a> {
    state_identity: PhysicalTmemStateIdentity,
    generation: u64,
    projection: &'a TmemGpuProjection,
}

impl TmemByteSource for ProjectionTmemSource<'_> {
    fn snapshot(&self) -> TmemSnapshotIdentity {
        TmemSnapshotIdentity::committed_from_parts(self.state_identity, self.generation)
    }

    #[inline]
    fn valid_byte(&self, address: u16) -> Option<u8> {
        let addr = usize::from(address);
        if addr >= self.projection.bytes.len() {
            return None;
        }
        let word = self.projection.validity_words[addr / 32];
        ((word >> (addr % 32)) & 1 != 0).then(|| self.projection.bytes[addr])
    }
}

struct CpuResidentSurface {
    key: ColorTargetKey,
    generation: SurfaceGeneration,
    bytes: Vec<u8>,
    coverage: ColorCoverageState,
}

struct CpuResidentZBuffer {
    key: ZBufferKey,
    generation: SurfaceGeneration,
    cells: Vec<DepthCell>,
}

/// Deterministic CPU reference backend implementing [`RdpRasterBackend`].
pub(crate) struct CpuRdpRasterBackend {
    backend_id: BackendInstanceId,
    next_surface_id: u64,
    next_z_buffer_id: u64,
    tmem_identity: PhysicalTmemStateIdentity,
    surfaces: HashMap<SurfaceId, CpuResidentSurface>,
    z_buffers: HashMap<ZBufferId, CpuResidentZBuffer>,
}

impl CpuRdpRasterBackend {
    pub(crate) fn new() -> Self {
        let tmem_identity = PhysicalTmemState::try_new()
            .expect("4 KiB physical TMEM state allocation cannot fail on host")
            .identity();
        Self {
            backend_id: BackendInstanceId::mint(),
            next_surface_id: 0,
            next_z_buffer_id: 0,
            tmem_identity,
            surfaces: HashMap::new(),
            z_buffers: HashMap::new(),
        }
    }
}

impl Default for CpuRdpRasterBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuRdpRasterBackend {
    fn execute_fill(surface: &mut CpuResidentSurface, op: RdpFillRectOp) {
        let format = surface.key.format();
        let extent = surface.key.extent();
        let bpp = format.bytes_per_pixel() as usize;
        let rect: FillPixelRectangle = op.rect();
        let fill_color = op.fill_color();

        for y in rect.y0()..=rect.y1() {
            let row_base = (y * extent.width()) as usize;
            for x in rect.x0()..=rect.x1() {
                let pixel_index = row_base + x as usize;
                let offset = pixel_index * bpp;
                match format {
                    ColorTargetFormat::Rgba16 => {
                        let halfword = if x.is_multiple_of(2) {
                            (fill_color.value() >> 16) as u16
                        } else {
                            fill_color.value() as u16
                        };
                        surface.bytes[offset..offset + 2].copy_from_slice(&halfword.to_be_bytes());
                        let cov = if (halfword & 1) != 0 {
                            Coverage::FULL
                        } else {
                            Coverage::new(1)
                        };
                        surface.coverage.set_exact(pixel_index, cov);
                    }
                    ColorTargetFormat::Rgba32 => {
                        // Matches `fill.rs::decode_fill_cycle_pixel` + `execute_fill_rectangle` bit-for-bit.
                        let decoded = decode_fill_cycle_pixel(fill_color, format, x);
                        surface.bytes[offset..offset + 4].copy_from_slice(&[
                            decoded.red,
                            decoded.green,
                            decoded.blue,
                            decoded.alpha,
                        ]);
                        surface.coverage.set_exact(
                            pixel_index,
                            Coverage::from_stored(fill_color.rgba32()[3] >> 5),
                        );
                    }
                }
            }
        }
    }

    fn execute_texrect(
        tmem_identity: PhysicalTmemStateIdentity,
        surface: &mut CpuResidentSurface,
        op: &RdpTexRectOp,
    ) -> Result<(), RdpRasterError> {
        let format = surface.key.format();
        let extent = surface.key.extent();
        let bpp = format.bytes_per_pixel() as usize;
        let evaluation = admitted_cycle_evaluation(op.other_mode().cycle_type())?;

        let crate::targets::PrimitiveClip::Visible(clipped) = clip_texrect_extent_for_cycle(
            op.draw(),
            op.scissor(),
            extent.width(),
            extent.height(),
            op.other_mode().cycle_type(),
        ) else {
            return Ok(());
        };
        require_resolved_two_cycle_memory_handoff(
            op.blend_registers().mode_state(op.other_mode()),
        )?;

        let sampler0 = match op.tile() {
            Some(tile0) => {
                tile0.count_power_on("rdp.tile_unset");
                let s0 = PreparedTextureSampler::try_new(
                    tile0.descriptor(),
                    tile0.size(),
                    op.lut_mode(),
                    op.filter(),
                )
                .map_err(|source| TexrectExecutionError::Sample {
                    column: 0,
                    row: 0,
                    source,
                })?;
                let p0 = if tile0.size().low_t().integer() & 1 == 1 {
                    TmemFirstRowParity::Odd
                } else {
                    TmemFirstRowParity::Even
                };
                Some((s0, p0))
            }
            None => None,
        };

        let sampler1 = match op.tile1() {
            Some(tile1) => {
                tile1.count_power_on("rdp.tile_unset");
                let s1 = PreparedTextureSampler::try_new(
                    tile1.descriptor(),
                    tile1.size(),
                    op.lut_mode(),
                    op.filter(),
                )
                .map_err(|source| TexrectExecutionError::Sample {
                    column: 0,
                    row: 0,
                    source,
                })?;
                let p1 = if tile1.size().low_t().integer() & 1 == 1 {
                    TmemFirstRowParity::Odd
                } else {
                    TmemFirstRowParity::Even
                };
                Some((s1, p1))
            }
            None => None,
        };

        let tmem_source = ProjectionTmemSource {
            state_identity: tmem_identity,
            generation: op.tmem().id().get(),
            projection: op.tmem().projection(),
        };
        let mut bound0 = sampler0.as_ref().map(|(s, p)| (s.bind(&tmem_source), *p));
        let mut bound1 = sampler1.as_ref().map(|(s, p)| (s.bind(&tmem_source), *p));

        let blend_state = op.blend_registers().mode_state(op.other_mode());
        let stages = crate::targets::fragment::TexrectFragmentStages::try_new(
            op.other_mode(),
            op.blend_registers().blend_color,
        )?;
        let terminal = PreparedFragmentTerminal::new(format, blend_state, stages);

        let prepared_combiner = match evaluation {
            TexrectCombinerEvaluation::BlitsTheTexel => None,
            TexrectCombinerEvaluation::OneCycle | TexrectCombinerEvaluation::TwoCycle => {
                let cycles = evaluation.validated_cycles().expect("1/2-cycle has cycles");
                let validated = op.combiner().shading().validate_combiner_program(cycles)?;
                let base_inputs = validated.base_inputs();
                Some(PreparedCombiner::new_with_texel1(
                    op.combiner().params(),
                    base_inputs,
                    evaluation == TexrectCombinerEvaluation::TwoCycle,
                    true,
                    bound1.is_none(),
                ))
            }
        };

        let draw = op.draw();
        let width_usize = extent.width() as usize;

        for src_row in clipped.first_row()..clipped.row_limit() {
            let dst_y = draw.top() + src_row;
            let row_base = dst_y as usize * width_usize;
            for src_col in clipped.first_column()..clipped.column_limit() {
                let dst_x = draw.left() + src_col;
                let (tex0, tex1) = if bound0.is_some() || bound1.is_some() {
                    let (s_raw, t_raw) = draw.coordinates_at(src_col, src_row);
                    let coords = PointSampleCoordinates::new(
                        TextureCoordinateS10_5::from_raw(s_raw),
                        TextureCoordinateS10_5::from_raw(t_raw),
                    );
                    let tex0 = match &mut bound0 {
                        Some((b0, p0)) => b0
                            .sample(PointSampleRequest::new(coords, *p0))
                            .map_err(|source| TexrectExecutionError::Sample {
                                column: src_col,
                                row: src_row,
                                source,
                            })?,
                        None => [0u8; 4],
                    };
                    let tex1 = match &mut bound1 {
                        Some((b1, p1)) => b1
                            .sample(PointSampleRequest::new(coords, *p1))
                            .map_err(|source| TexrectExecutionError::Sample {
                                column: src_col,
                                row: src_row,
                                source,
                            })?,
                        None => [0u8; 4],
                    };
                    (tex0, tex1)
                } else {
                    ([0u8; 4], [0u8; 4])
                };
                let rgba = match &prepared_combiner {
                    Some(combiner) => combiner.combine_rgba8_pair(tex0, tex1, [0.0; 4]),
                    None => tex0,
                };
                let pixel_index = row_base + dst_x as usize;
                let offset = pixel_index * bpp;
                let cells = surface.coverage.cells_mut();
                let outcome = terminal.execute_exact_coverage_outcome(
                    &mut surface.bytes[offset..offset + bpp],
                    rgba,
                    src_col,
                    src_row,
                    Coverage::FULL,
                    Coverage::new(cells[pixel_index]),
                )?;
                cells[pixel_index] = outcome.destination.count();
            }
        }
        Ok(())
    }

    fn execute_raw_triangle(
        tmem_identity: PhysicalTmemStateIdentity,
        surface: &mut CpuResidentSurface,
        mut depth_cells: Option<&mut [DepthCell]>,
        op: &RdpRawTriangleOp,
    ) -> Result<(), RdpRasterError> {
        let format = surface.key.format();
        let extent = surface.key.extent();
        let bpp = format.bytes_per_pixel() as usize;
        let width_usize = extent.width() as usize;
        let tri = op.triangle();
        let bounds = op.bounds();
        let evaluation = admitted_cycle_evaluation(op.other_mode().cycle_type())?;
        let cycles = evaluation
            .validated_cycles()
            .ok_or(RdpRasterError::UnsupportedTriangleCycle(
                op.other_mode().cycle_type(),
            ))?;
        let shade_planes = tri.shade().map(triangle_span::shade_planes);
        let tex_planes = tri.texture().map(triangle_span::texture_planes);
        let validated = op.combiner().shading().validate_combiner_program_for_tiles(
            CombinerPrimitive::Triangle,
            cycles,
            op.texture().is_some(),
            false,
            LodFractionSource::Unavailable,
        )?;
        let base_inputs = validated.base_inputs();
        let prepared_combiner = PreparedCombiner::new(
            op.combiner().params(),
            base_inputs,
            evaluation == TexrectCombinerEvaluation::TwoCycle,
            shade_planes.is_none(),
        );

        let blend_state = op.blend_registers().mode_state(op.other_mode());
        let stages = crate::targets::fragment::TexrectFragmentStages::try_new(
            op.other_mode(),
            op.blend_registers().blend_color,
        )?;
        let terminal = PreparedFragmentTerminal::new(format, blend_state, stages);

        let tmem_source = op.texture().map(|tex| ProjectionTmemSource {
            state_identity: tmem_identity,
            generation: tex.tmem().id().get(),
            projection: tex.tmem().projection(),
        });
        let sampler = match op.texture() {
            Some(tex) => {
                let s = PreparedTextureSampler::try_new(
                    tex.tile().descriptor(),
                    tex.tile().size(),
                    tex.lut_mode(),
                    tex.filter(),
                )
                .map_err(|source| TexrectExecutionError::Sample {
                    column: 0,
                    row: 0,
                    source,
                })?;
                let parity = if tex.tile().size().low_t().integer() & 1 == 1 {
                    TmemFirstRowParity::Odd
                } else {
                    TmemFirstRowParity::Even
                };
                Some((s, parity, tex.perspective() == TexturePerspective::Perspective))
            }
            None => None,
        };
        let mut bound_sampler = match (&sampler, &tmem_source) {
            (Some((s, p, persp)), Some(src)) => Some((s.bind(src), *p, *persp)),
            _ => None,
        };

        let depth_mode = op.depth_mode();
        let depth_active = depth_mode.compare() == DepthToggle::Enabled
            || depth_mode.update() == DepthToggle::Enabled;
        let depth_pixel_plane = if depth_active && depth_mode.source() == DepthSource::Pixel {
            let plane = triangle_span::depth_plane(
                tri.depth().expect("validated triangle carries depth plane"),
            );
            let dz = triangle_span::depth_delta_z(plane);
            Some((plane, dz))
        } else {
            None
        };
        let depth_prim = if depth_active && depth_mode.source() == DepthSource::Primitive {
            let prim = op
                .prim_depth()
                .expect("validated triangle carries prim depth");
            Some((u32::from(prim.z() & 0x7fff) << 3, prim.dz()))
        } else {
            None
        };

        let im_rd = op.other_mode().image_read_enabled();
        let mut handoff_checked = false;

        for y in bounds.y0()..(bounds.y0() + bounds.height()) {
            let attr_span = triangle_span::AttributeSpanRow::new(tri, y as i32);
            let cov_sampler = triangle_span::AttributeSampleRow::new(tri, y as i32);
            let row_base = y as usize * width_usize;
            for x in bounds.x0()..(bounds.x0() + bounds.width()) {
                let Some(mask) = cov_sampler.coverage_mask(x as i32) else {
                    continue;
                };
                if !handoff_checked {
                    require_resolved_two_cycle_memory_handoff(blend_state)?;
                    handoff_checked = true;
                }
                let prim_cov = mask.coverage();
                let first_bit = mask.0.trailing_zeros();

                let (shade_rgba, shade_alpha_u8) = match shade_planes {
                    Some(planes) => {
                        let shade_alpha_u8 = triangle_span::AttributeSpanRow::shade_component(
                            planes[3],
                            attr_span.interpolate(planes[3], x as i32),
                            first_bit,
                        );
                        (
                            [
                                f32::from(triangle_span::AttributeSpanRow::shade_component(
                                    planes[0],
                                    attr_span.interpolate(planes[0], x as i32),
                                    first_bit,
                                )) / 255.0,
                                f32::from(triangle_span::AttributeSpanRow::shade_component(
                                    planes[1],
                                    attr_span.interpolate(planes[1], x as i32),
                                    first_bit,
                                )) / 255.0,
                                f32::from(triangle_span::AttributeSpanRow::shade_component(
                                    planes[2],
                                    attr_span.interpolate(planes[2], x as i32),
                                    first_bit,
                                )) / 255.0,
                                f32::from(shade_alpha_u8) / 255.0,
                            ],
                            shade_alpha_u8,
                        )
                    }
                    None => ([0.0; 4], 0),
                };

                let texel = match (&mut bound_sampler, tex_planes) {
                    (Some((bs, parity, perspective)), Some(planes)) => {
                        let stw = [
                            attr_span.interpolate(planes[0], x as i32),
                            attr_span.interpolate(planes[1], x as i32),
                            attr_span.interpolate(planes[2], x as i32),
                        ];
                        let (s, t) = triangle_span::texture_coordinates_s10_5(stw, *perspective);
                        let coords = PointSampleCoordinates::new(
                            TextureCoordinateS10_5::from_raw(s),
                            TextureCoordinateS10_5::from_raw(t),
                        );
                        bs.sample(PointSampleRequest::new(coords, *parity))
                            .map_err(|source| TexrectExecutionError::Sample {
                                column: x,
                                row: y,
                                source,
                            })?
                    }
                    _ => [0u8; 4],
                };

                let pixel_index = row_base + x as usize;
                let frag_depth = if let Some((plane, dz)) = depth_pixel_plane {
                    let span_val = attr_span.interpolate_depth(plane, x as i32);
                    let wz = triangle_span::AttributeSpanRow::depth_working_z(
                        plane, span_val, first_bit,
                    );
                    Some((wz, dz))
                } else {
                    depth_prim
                };

                if depth_mode.compare() == DepthToggle::Enabled {
                    let (frag_z, frag_dz) = frag_depth.expect("depth active implies frag_depth");
                    let cells_ref = depth_cells
                        .as_deref()
                        .ok_or(RdpRasterError::MissingDepthAttachment)?;
                    let (mem_z, mem_dz) = cells_ref[pixel_index];
                    let rel = crate::depth_mode::relations(frag_z.min(0x3ffff), frag_dz, mem_z, mem_dz);
                    let mem_cov = Coverage::new(surface.coverage.cells()[pixel_index]);
                    let im_rd_wraps = if im_rd {
                        prim_cov.count() + mem_cov.count() > Coverage::FULL.count()
                    } else {
                        // Memory coverage reads as 8 (`crate::coverage::memory_coverage`).
                        true
                    };
                    let decision = crate::depth_mode::depth_mode_decision(
                        depth_mode.surface_mode(),
                        rel,
                        im_rd_wraps,
                        op.other_mode().image_read(),
                    );
                    // With IM_RD clear the refusal stands only for a fragment
                    // that survives coverage-alpha and the alpha compare
                    // (paraLLEl-RDP `shading.h:338-350`); every such fragment
                    // still wraps. With IM_RD set it refuses before both.
                    if !im_rd
                        && decision
                            == crate::depth_mode::DepthModeDecision::UnsupportedInterpenetratingCoverageAdjustment
                    {
                        let rgba = prepared_combiner.combine_rgba8_pair(texel, [0; 4], shade_rgba);
                        if terminal.surviving_coverage(rgba, prim_cov)?.is_none() {
                            continue;
                        }
                    }
                    match decision {
                        crate::depth_mode::DepthModeDecision::Pass => {}
                        crate::depth_mode::DepthModeDecision::Reject => continue,
                        crate::depth_mode::DepthModeDecision::UnsupportedInterpenetratingCoverageAdjustment => {
                            return Err(RdpRasterError::TexrectValidation(
                                TexrectExecutionError::UnsupportedInterpenetratingCoverageAdjustment {
                                    column: x,
                                    row: y,
                                    pixel_coverage: prim_cov.count(),
                                    memory_coverage: Some(mem_cov.count()),
                                },
                            ));
                        }
                    }
                }

                let rgba = prepared_combiner.combine_rgba8_pair(texel, [0; 4], shade_rgba);
                let offset = pixel_index * bpp;
                let cells = surface.coverage.cells_mut();
                let outcome = terminal.execute_exact_coverage_outcome_with_shade_alpha(
                    &mut surface.bytes[offset..offset + bpp],
                    rgba,
                    x,
                    y,
                    prim_cov,
                    Coverage::new(cells[pixel_index]),
                    shade_alpha_u8,
                )?;
                cells[pixel_index] = outcome.destination.count();

                if outcome.wrote_color && depth_mode.update() == DepthToggle::Enabled {
                    let (frag_z, frag_dz) = frag_depth.expect("depth active implies frag_depth");
                    let quantized_z = crate::depth_mode::decode_z(crate::depth_mode::encode_z(frag_z));
                    let encoded_dz = crate::depth_mode::encode_delta_z(frag_dz);
                    let cells_mut = depth_cells
                        .as_deref_mut()
                        .ok_or(RdpRasterError::MissingDepthAttachment)?;
                    cells_mut[pixel_index] = (quantized_z, encoded_dz);
                }
            }
        }
        Ok(())
    }
}

impl RdpRasterBackend for CpuRdpRasterBackend {
    fn create_surface(
        &mut self,
        key: ColorTargetKey,
        seed: SurfaceSeed<'_>,
    ) -> Result<ColorDepthSurfaceHandle, RdpRasterError> {
        let expected_pixels = key.extent().pixels() as usize;
        let zeroed_bytes_and_cov = || {
            let mut cov = ColorCoverageState::unknown(key.extent());
            for pixel in 0..expected_pixels {
                cov.set_exact(pixel, Coverage::FULL);
            }
            let bytes = match key.format() {
                ColorTargetFormat::Rgba16 => {
                    let mut b = vec![0u8; expected_pixels * 2];
                    for chunk in b.chunks_exact_mut(2) {
                        chunk[1] = 1;
                    }
                    b
                }
                ColorTargetFormat::Rgba32 => {
                    let mut b = vec![0u8; expected_pixels * 4];
                    for chunk in b.chunks_exact_mut(4) {
                        chunk[3] = 0xe0;
                    }
                    b
                }
            };
            (bytes, cov)
        };
        let (bytes, coverage) = match seed {
            SurfaceSeed::ZeroedFullCoverage => zeroed_bytes_and_cov(),
            SurfaceSeed::Existing { bytes, coverage } => {
                validate_seed_bytes_and_coverage(key, bytes, coverage)?;
                (bytes.to_vec(), coverage.clone())
            }
        };
        let id = SurfaceId::new(self.next_surface_id);
        self.next_surface_id += 1;
        let handle =
            ColorDepthSurfaceHandle::new(self.backend_id, id, key, SurfaceResidency::CpuResident);
        self.surfaces.insert(
            id,
            CpuResidentSurface {
                key,
                generation: handle.generation(),
                bytes,
                coverage,
            },
        );
        Ok(handle)
    }

    fn create_z_buffer(
        &mut self,
        key: ZBufferKey,
        seed: DepthSeed<'_>,
    ) -> Result<ZBufferHandle, RdpRasterError> {
        let cells = materialize_depth_seed(key.extent(), seed)?;
        let id = ZBufferId::new(self.next_z_buffer_id);
        self.next_z_buffer_id += 1;
        let handle = ZBufferHandle::new(self.backend_id, id, key, SurfaceResidency::CpuResident);
        self.z_buffers.insert(
            id,
            CpuResidentZBuffer {
                key,
                generation: handle.generation(),
                cells,
            },
        );
        Ok(handle)
    }

    fn submit_batch(
        &mut self,
        surface: &mut ColorDepthSurfaceHandle,
        mut depth: RdpBatchDepthAttachment<'_>,
        batch: &RdpDrawBatch,
    ) -> Result<BatchSubmitFences, RdpRasterError> {
        if surface.backend_id() != self.backend_id {
            return Err(RdpRasterError::BackendMismatch {
                expected: self.backend_id,
                handle: surface.backend_id(),
            });
        }
        let tmem_identity = self.tmem_identity;
        let resident = self
            .surfaces
            .get_mut(&surface.id())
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
        if batch.requires_depth() && matches!(depth, RdpBatchDepthAttachment::None) {
            return Err(RdpRasterError::MissingDepthAttachment);
        }
        let resident_z = match &mut depth {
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
                    .get_mut(&z_handle.id())
                    .ok_or(RdpRasterError::UnknownZBuffer(z_handle.id()))?;
                if rz.key.extent() != resident.key.extent() {
                    return Err(RdpRasterError::DepthExtentMismatch {
                        color: resident.key.extent(),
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
                Some(rz)
            }
        };
        let mut depth_cells = resident_z.map(|rz| rz.cells.as_mut_slice());
        for cmd in batch.commands() {
            match cmd {
                RdpDrawCommand::FillRect(op) => Self::execute_fill(resident, *op),
                RdpDrawCommand::TexRect(op) => Self::execute_texrect(tmem_identity, resident, op)?,
                RdpDrawCommand::RawTriangle(op) => {
                    Self::execute_raw_triangle(tmem_identity, resident, depth_cells.as_deref_mut(), op)?
                }
            }
        }
        let gen = surface.advance_generation();
        resident.generation = gen;
        let color_fence = ReadbackFence::new(self.backend_id, surface.id(), gen);
        let depth_fence = match depth {
            RdpBatchDepthAttachment::None => None,
            RdpBatchDepthAttachment::Bound(z_handle) => {
                if batch.updates_depth() {
                    let z_gen = z_handle.advance_generation();
                    self.z_buffers
                        .get_mut(&z_handle.id())
                        .expect("validated above")
                        .generation = z_gen;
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
            .get(&surface.id())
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
        Ok(SurfaceReadback {
            key: resident.key,
            generation: resident.generation,
            bytes: resident.bytes.clone(),
            coverage: resident.coverage.clone(),
        })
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
            .get(&z_buffer.id())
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
        Ok(ZBufferReadback {
            key: resident.key,
            generation: resident.generation,
            cells: resident.cells.clone(),
        })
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

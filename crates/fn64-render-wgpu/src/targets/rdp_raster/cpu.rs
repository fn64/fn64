//! Deterministic CPU reference implementation of [`RdpRasterBackend`].
//!
//! Executes validated [`RdpFillRectOp`] and [`RdpTexRectOp`] batches using the
//! crate's existing reference-verified `fill`, `tmem`, `combiner`, and
//! `fragment` stages, serving as the bit-exact pixel-diff oracle for
//! [`super::gpu::GpuRdpRasterBackend`].

use std::collections::HashMap;

use crate::combiner::PreparedCombiner;
use crate::coverage::Coverage;
use crate::targets::fill::{decode_fill_cycle_pixel, FillPixelRectangle};
use crate::targets::fragment::{
    admitted_cycle_evaluation, PreparedFragmentTerminal, TexrectCombinerEvaluation,
};
use crate::targets::texrect::clip_texrect_extent;
use crate::targets::{ColorCoverageState, ColorTargetFormat, ColorTargetKey};
use crate::tmem::{
    PhysicalTmemState, PhysicalTmemStateIdentity, PointSampleCoordinates, PointSampleRequest,
    PreparedTextureSampler, TextureCoordinateS10_5, TmemByteSource, TmemFirstRowParity,
    TmemGpuProjection, TmemSnapshotIdentity,
};

use super::{
    validate_seed_bytes_and_coverage, BackendInstanceId, ColorDepthSurfaceHandle, RdpDrawBatch,
    RdpDrawCommand, RdpFillRectOp, RdpRasterBackend, RdpRasterError, RdpTexRectOp, ReadbackFence,
    SurfaceGeneration, SurfaceId, SurfaceReadback, SurfaceResidency, SurfaceSeed,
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

/// Deterministic CPU reference backend implementing [`RdpRasterBackend`].
pub(crate) struct CpuRdpRasterBackend {
    backend_id: BackendInstanceId,
    next_surface_id: u64,
    tmem_identity: PhysicalTmemStateIdentity,
    surfaces: HashMap<SurfaceId, CpuResidentSurface>,
}

impl CpuRdpRasterBackend {
    pub(crate) fn new() -> Self {
        let tmem_identity = PhysicalTmemState::try_new()
            .expect("4 KiB physical TMEM state allocation cannot fail on host")
            .identity();
        Self {
            backend_id: BackendInstanceId::mint(),
            next_surface_id: 0,
            tmem_identity,
            surfaces: HashMap::new(),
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
                        surface
                            .coverage
                            .set_exact(pixel_index, Coverage::from_stored(fill_color.rgba32()[3] >> 5));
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

        let crate::targets::PrimitiveClip::Visible(clipped) = clip_texrect_extent(
            op.draw(),
            op.scissor(),
            extent.width(),
            extent.height(),
        ) else {
            return Ok(());
        };

        let sampler0 = PreparedTextureSampler::try_new(
            op.tile().descriptor(),
            op.tile().size(),
            op.lut_mode(),
            op.filter(),
        )
        .map_err(|source| crate::targets::fragment::TexrectExecutionError::Sample {
            column: 0,
            row: 0,
            source,
        })?;
        let parity0 = if op.tile().size().low_t().integer() & 1 == 1 {
            TmemFirstRowParity::Odd
        } else {
            TmemFirstRowParity::Even
        };

        let sampler1 = match op.tile1() {
            Some(tile1) => {
                let s1 = PreparedTextureSampler::try_new(
                    tile1.descriptor(),
                    tile1.size(),
                    op.lut_mode(),
                    op.filter(),
                )
                .map_err(|source| crate::targets::fragment::TexrectExecutionError::Sample {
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
        let mut bound0 = sampler0.bind(&tmem_source);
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
                let (s_raw, t_raw) = draw.coordinates_at(src_col, src_row);
                let coords = PointSampleCoordinates::new(
                    TextureCoordinateS10_5::from_raw(s_raw),
                    TextureCoordinateS10_5::from_raw(t_raw),
                );
                let tex0 = bound0
                    .sample(PointSampleRequest::new(coords, parity0))
                    .map_err(|source| crate::targets::fragment::TexrectExecutionError::Sample {
                        column: src_col,
                        row: src_row,
                        source,
                    })?;
                let tex1 = match &mut bound1 {
                    Some((b1, p1)) => b1
                        .sample(PointSampleRequest::new(coords, *p1))
                        .map_err(|source| {
                            crate::targets::fragment::TexrectExecutionError::Sample {
                                column: src_col,
                                row: src_row,
                                source,
                            }
                        })?,
                    None => [0u8; 4],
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
}

impl RdpRasterBackend for CpuRdpRasterBackend {
    fn create_surface(
        &mut self,
        key: ColorTargetKey,
        seed: SurfaceSeed<'_>,
    ) -> Result<ColorDepthSurfaceHandle, RdpRasterError> {
        let expected_pixels = key.extent().pixels() as usize;
        let (bytes, coverage) = match seed {
            SurfaceSeed::ZeroedFullCoverage => {
                let mut cov = ColorCoverageState::unknown(key.extent());
                for pixel in 0..expected_pixels {
                    cov.set_exact(pixel, Coverage::FULL);
                }
                let bytes = match key.format() {
                    ColorTargetFormat::Rgba16 => {
                        let mut b = vec![0u8; expected_pixels * 2];
                        for chunk in b.chunks_exact_mut(2) {
                            chunk[1] = 1; // low bit = 1 matches Coverage::FULL
                        }
                        b
                    }
                    ColorTargetFormat::Rgba32 => {
                        let mut b = vec![0u8; expected_pixels * 4];
                        for chunk in b.chunks_exact_mut(4) {
                            chunk[3] = 0xe0; // top 3 bits = 7 matches Coverage::FULL
                        }
                        b
                    }
                };
                (bytes, cov)
            }
            SurfaceSeed::ExistingBytes { bytes, coverage } => {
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

    fn submit_batch(
        &mut self,
        surface: &mut ColorDepthSurfaceHandle,
        batch: &RdpDrawBatch,
    ) -> Result<ReadbackFence, RdpRasterError> {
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
        for cmd in batch.commands() {
            match cmd {
                RdpDrawCommand::FillRect(op) => Self::execute_fill(resident, *op),
                RdpDrawCommand::TexRect(op) => Self::execute_texrect(tmem_identity, resident, op)?,
            }
        }
        let gen = surface.advance_generation();
        resident.generation = gen;
        Ok(ReadbackFence::new(self.backend_id, surface.id(), gen))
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
}

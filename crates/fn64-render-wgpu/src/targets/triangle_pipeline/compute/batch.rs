use super::super::params::validate_triangle_extent;
use super::super::readback::map_and_read_prefixes;
use super::super::{TrianglePipelineError, TrianglePipelineRenderer, TMEM_SAMPLE_STATUS_OK};
#[cfg(all(test, feature = "host-gpu-tests"))]
use super::{ComputeCoverageTriangle, TriangleTargetExtent};
use super::{ComputeHotColorBatch, ComputeHotColorBuffers, COMPUTE_COVERAGE_TRIANGLE_BYTES};
#[cfg(all(test, feature = "host-gpu-tests"))]
use crate::tmem::{TileBindingParams, TmemGpuProjection};

struct PreparedComputeHotColorBatch {
    expected_bytes: usize,
    triangle_bytes: u64,
    target_bytes: u64,
    status_bytes: u64,
    workgroups: u32,
    packed_triangles: Vec<u8>,
    params: Vec<u8>,
    padded_target: Vec<u8>,
    work_items: Vec<u8>,
    work_triangle_indices: Vec<u8>,
}

impl TrianglePipelineRenderer {
    /// Execute the leading WM2000 census state over a packed RGBA16 target.
    /// All triangles share one immutable committed-TMEM projection and tile
    /// binding; callers must split at a TMEM identity change.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub fn compute_triangle_hot_color(
        &mut self,
        extent: TriangleTargetExtent,
        resident_bytes: &[u8],
        triangles: &[ComputeCoverageTriangle],
        tmem: &TmemGpuProjection,
        tile: TileBindingParams,
    ) -> Result<Vec<u8>, TrianglePipelineError> {
        let mut outputs = self.compute_triangle_hot_color_batches(&[ComputeHotColorBatch {
            extent,
            resident_bytes,
            triangles,
            tmem,
            tile,
        }])?;
        Ok(outputs
            .pop()
            .expect("one submitted compute-color batch returns one target"))
    }

    pub(crate) fn compute_triangle_hot_color_batches(
        &mut self,
        batches: &[ComputeHotColorBatch<'_>],
    ) -> Result<Vec<Vec<u8>>, TrianglePipelineError> {
        if batches.is_empty() {
            return Err(TrianglePipelineError::EmptyCoverageBatch);
        }
        let limits = self.gpu.device.limits();
        let mut prepared = Vec::with_capacity(batches.len());
        for batch in batches {
            validate_triangle_extent(batch.extent)?;
            if batch.triangles.is_empty() {
                return Err(TrianglePipelineError::EmptyCoverageBatch);
            }
            let pixels = batch
                .extent
                .width
                .checked_mul(batch.extent.height)
                .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
            let expected_bytes = usize::try_from(pixels)
                .ok()
                .and_then(|count| count.checked_mul(2))
                .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
            if batch.resident_bytes.len() != expected_bytes {
                return Err(TrianglePipelineError::ComputeColorTargetLength {
                    expected: expected_bytes,
                    actual: batch.resident_bytes.len(),
                });
            }
            let triangle_count = u32::try_from(batch.triangles.len())
                .map_err(|_| TrianglePipelineError::CoverageSizeOverflow)?;
            let triangle_bytes = u64::from(triangle_count) * COMPUTE_COVERAGE_TRIANGLE_BYTES;
            let word_count = pixels.div_ceil(2);
            let target_bytes = u64::from(word_count) * 4;
            let status_bytes = u64::from(pixels) * 4;
            let work_item_bytes = u64::from(word_count) * 12;
            let work_triangle_index_bytes = u64::from(triangle_count) * 4;
            let workgroups = word_count.div_ceil(64);
            if workgroups > limits.max_compute_workgroups_per_dimension
                || triangle_bytes > limits.max_buffer_size
                || triangle_bytes > u64::from(limits.max_storage_buffer_binding_size)
                || target_bytes > limits.max_buffer_size
                || target_bytes > u64::from(limits.max_storage_buffer_binding_size)
                || status_bytes > limits.max_buffer_size
                || status_bytes > u64::from(limits.max_storage_buffer_binding_size)
                || work_item_bytes > limits.max_buffer_size
                || work_item_bytes > u64::from(limits.max_storage_buffer_binding_size)
                || work_triangle_index_bytes > limits.max_buffer_size
                || work_triangle_index_bytes > u64::from(limits.max_storage_buffer_binding_size)
            {
                return Err(TrianglePipelineError::CoverageTooLarge);
            }
            let mut packed_triangles = Vec::with_capacity(triangle_bytes as usize);
            for triangle in batch.triangles {
                packed_triangles.extend_from_slice(&triangle.storage_bytes());
            }
            let mut work_items = Vec::with_capacity(work_item_bytes as usize);
            for target_word in 0..word_count {
                for word in [target_word, 0, triangle_count] {
                    work_items.extend_from_slice(&word.to_le_bytes());
                }
            }
            let mut work_triangle_indices = Vec::with_capacity(work_triangle_index_bytes as usize);
            for triangle_index in 0..triangle_count {
                work_triangle_indices.extend_from_slice(&triangle_index.to_le_bytes());
            }
            let mut params = Vec::with_capacity(32);
            for word in [
                batch.extent.width,
                batch.extent.height,
                pixels,
                triangle_count,
                0,
                word_count,
                0,
                0,
            ] {
                params.extend_from_slice(&word.to_le_bytes());
            }
            let mut padded_target = batch.resident_bytes.to_vec();
            padded_target.resize(target_bytes as usize, 0);
            prepared.push(PreparedComputeHotColorBatch {
                expected_bytes,
                triangle_bytes,
                target_bytes,
                status_bytes,
                workgroups,
                packed_triangles,
                params,
                padded_target,
                work_items,
                work_triangle_indices,
            });
        }
        for (index, batch) in prepared.iter().enumerate() {
            let replacement = self
                .compute_hot_color_buffers
                .get(index)
                .is_some_and(|buffers| {
                    !buffers.fits(
                        batch.triangle_bytes,
                        batch.target_bytes,
                        batch.status_bytes,
                        1,
                        batch.work_items.len() as u64,
                        batch.work_triangle_indices.len() as u64,
                        batch.target_bytes,
                    )
                });
            if index == self.compute_hot_color_buffers.len() || replacement {
                let compute_pipeline = self.compute_triangle_color_pipeline();
                let buffers = ComputeHotColorBuffers::new(
                    &self.gpu.device,
                    compute_pipeline,
                    batch.triangle_bytes,
                    batch.target_bytes,
                    batch.status_bytes,
                    1,
                    batch.work_items.len() as u64,
                    batch.work_triangle_indices.len() as u64,
                    batch.target_bytes,
                );
                if index == self.compute_hot_color_buffers.len() {
                    self.compute_hot_color_buffers.push(buffers);
                } else {
                    self.compute_hot_color_buffers[index] = buffers;
                }
                self.compute_hot_color_resource_generations = self
                    .compute_hot_color_resource_generations
                    .checked_add(1)
                    .expect("compute-color resource generation overflow");
            }
        }
        for (index, (batch, input)) in prepared.iter().zip(batches).enumerate() {
            let buffers = &self.compute_hot_color_buffers[index];
            self.gpu
                .queue
                .write_buffer(&buffers.triangle, 0, &batch.packed_triangles);
            self.gpu
                .queue
                .write_buffer(&buffers.params, 0, &batch.params);
            self.gpu
                .queue
                .write_buffer(&buffers.work_items, 0, &batch.work_items);
            self.gpu.queue.write_buffer(
                &buffers.work_triangle_indices,
                0,
                &batch.work_triangle_indices,
            );
            self.gpu
                .queue
                .write_buffer(&buffers.target, 0, &batch.padded_target);
            self.gpu
                .queue
                .write_buffer(&buffers.tmem_bytes, 0, &input.tmem.byte_words_bytes());
            self.gpu.queue.write_buffer(
                &buffers.tmem_validity,
                0,
                &input.tmem.validity_words_bytes(),
            );
            self.gpu
                .queue
                .write_buffer(&buffers.tile, 0, &input.tile.to_bytes());
        }
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-compute-hot-color"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fn64-compute-hot-color"),
                timestamp_writes: None,
            });
            pass.set_pipeline(self.compute_triangle_color_pipeline());
            for (index, batch) in prepared.iter().enumerate() {
                let buffers = &self.compute_hot_color_buffers[index];
                pass.set_bind_group(0, &buffers.tmem_group, &[]);
                pass.set_bind_group(1, &buffers.compute_group, &[]);
                pass.dispatch_workgroups(batch.workgroups, 1, 1);
            }
        }
        for (index, batch) in prepared.iter().enumerate() {
            let buffers = &self.compute_hot_color_buffers[index];
            encoder.copy_buffer_to_buffer(
                &buffers.target,
                0,
                &buffers.target_readback,
                0,
                batch.target_bytes,
            );
            encoder.copy_buffer_to_buffer(
                &buffers.status,
                0,
                &buffers.status_readback,
                0,
                batch.status_bytes,
            );
        }
        let poll_timeout = self.gpu.poll_timeout();
        let _submission = self.gpu.queue.submit([encoder.finish()]);
        let mut readbacks = Vec::with_capacity(prepared.len() * 2);
        for (index, batch) in prepared.iter().enumerate() {
            let buffers = &self.compute_hot_color_buffers[index];
            readbacks.push((&buffers.status_readback, batch.status_bytes));
            readbacks.push((&buffers.target_readback, batch.target_bytes));
        }
        self.sync_wait_count += 1;
        let mut mapped = map_and_read_prefixes(&self.gpu.device, &readbacks, poll_timeout)?;
        let mut outputs = Vec::with_capacity(prepared.len());
        let mut drained = mapped.drain(..);
        for (index, batch) in prepared.iter().enumerate() {
            let statuses = drained
                .next()
                .expect("batched status readback accompanies each batch");
            let mut bytes = drained
                .next()
                .expect("batched target readback accompanies each batch");
            if let Some((pixel, status)) = statuses
                .chunks_exact(4)
                .map(|word| u32::from_le_bytes(word.try_into().expect("four status bytes")))
                .enumerate()
                .find(|(_, status)| (*status & 0xff) != TMEM_SAMPLE_STATUS_OK)
            {
                return Err(TrianglePipelineError::ComputeColorBatchTmemStatus {
                    batch: index,
                    pixel,
                    status: status & 0xff,
                });
            }
            bytes.truncate(batch.expected_bytes);
            outputs.push(bytes);
        }
        Ok(outputs)
    }
}

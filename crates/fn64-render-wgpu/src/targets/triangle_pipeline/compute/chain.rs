use std::time::Instant;

use super::super::params::validate_triangle_extent;
use super::super::readback::map_and_read_prefixes;
use super::super::{
    TrianglePipelineError, TrianglePipelineRenderer, TriangleTargetExtent, TMEM_SAMPLE_STATUS_OK,
};
use super::{
    compute_chain_timing_enabled, compute_chain_timing_lap, compute_gpu_timing_enabled,
    ChainStatusReadback, ComputeHotColorBuffers, ComputeHotColorDispatch,
    COMPUTE_COVERAGE_TRIANGLE_BYTES,
};
use crate::tmem::{TILE_BINDING_PARAMS_BYTES, TMEM_BYTE_WORDS, TMEM_VALIDITY_WORDS};

struct PreparedComputeHotColorChainBatch {
    first_dispatch: usize,
    dispatch_count: usize,
    triangle_bytes: u64,
    target_bytes: u64,
    status_bytes: u64,
    tmem_state_count: u64,
    word_count: u32,
    workgroups: u32,
    draw_count: usize,
    packed_triangles: Vec<u8>,
    params: Vec<u8>,
    tmem_bytes: Vec<u8>,
    tmem_validity: Vec<u8>,
    tiles: Vec<u8>,
    work_items: Vec<u8>,
    work_triangle_indices: Vec<u8>,
    work_item_words: Vec<u32>,
}

pub(in crate::targets::triangle_pipeline) fn validate_compute_color_checkpoints(
    dispatches: usize,
    checkpoint_dispatch_limits: &[usize],
) -> Result<(), TrianglePipelineError> {
    let mut previous = 0usize;
    for (checkpoint, &dispatch_limit) in checkpoint_dispatch_limits.iter().enumerate() {
        if dispatch_limit <= previous || dispatch_limit > dispatches {
            return Err(TrianglePipelineError::ComputeColorCheckpointOrder {
                checkpoint,
                previous,
                dispatch_limit,
                dispatches,
            });
        }
        previous = dispatch_limit;
    }
    if previous != dispatches {
        return Err(TrianglePipelineError::ComputeColorCheckpointMissingFinal {
            final_checkpoint: previous,
            dispatches,
        });
    }
    Ok(())
}

pub(in crate::targets::triangle_pipeline) fn reconstruct_compute_color_checkpoints(
    resident_bytes: &[u8],
    checkpoint_words: &[u8],
    checkpoint_patches: &[Vec<(u32, u32)>],
) -> Vec<Vec<u8>> {
    let mut current = resident_bytes.to_vec();
    let mut outputs = Vec::with_capacity(checkpoint_patches.len());
    for patches in checkpoint_patches {
        for &(target_word, output_slot) in patches {
            let source = output_slot as usize * 4;
            let destination = target_word as usize * 4;
            let copy_len = 4.min(current.len() - destination);
            current[destination..destination + copy_len]
                .copy_from_slice(&checkpoint_words[source..source + copy_len]);
        }
        outputs.push(current.clone());
    }
    outputs
}

pub(in crate::targets::triangle_pipeline) fn for_each_compute_dispatch_word(
    extent: TriangleTargetExtent,
    dispatch: &ComputeHotColorDispatch<'_>,
    aligned_rectangles: bool,
    mut visit: impl FnMut(u32) -> Result<(), TrianglePipelineError>,
) -> Result<(), TrianglePipelineError> {
    if aligned_rectangles {
        let words_per_row = extent.width / 2;
        let first_column_word = dispatch.first_column / 2;
        let column_word_limit = (dispatch.first_column + dispatch.column_count) / 2;
        for row in dispatch.first_row..dispatch.first_row + dispatch.row_count {
            for column_word in first_column_word..column_word_limit {
                visit(row * words_per_row + column_word)?;
            }
        }
    } else {
        // A packed word can cross an odd-width row boundary. Match the prior
        // complete-contiguous-row fallback.
        let first_pixel = dispatch.first_row * extent.width;
        let pixel_limit = (dispatch.first_row + dispatch.row_count) * extent.width;
        for target_word in first_pixel / 2..pixel_limit.div_ceil(2) {
            visit(target_word)?;
        }
    }
    Ok(())
}

impl TrianglePipelineRenderer {
    /// Executes an ordered sequence of state-compatible dispatches against
    /// one packed RGBA16 target. A sparse word worklist preserves painter
    /// order while one compute pass selects each triangle's immutable
    /// TMEM/tile state. The chain performs one host target upload, one
    /// submission/wait, and one target readback regardless of the number of
    /// typed state boundaries. Each pixel retains its first TMEM refusal and
    /// the originating state index, so a later success cannot hide it.
    pub(crate) fn compute_triangle_hot_color_chain(
        &mut self,
        extent: TriangleTargetExtent,
        resident_bytes: &[u8],
        dispatches: &[ComputeHotColorDispatch<'_>],
    ) -> Result<Vec<u8>, TrianglePipelineError> {
        let mut outputs = self.compute_triangle_hot_color_chain_checkpoints(
            extent,
            resident_bytes,
            dispatches,
            &[dispatches.len()],
        )?;
        Ok(outputs
            .pop()
            .expect("a non-empty compute chain has its final checkpoint"))
    }

    /// Executes one ordered chain while retaining the exact target image at
    /// each requested dispatch boundary. One word-major pass writes only the
    /// packed words touched in each interval to deterministic sparse output
    /// slots; the host reconstructs full images for the existing publication
    /// boundary. A caller can therefore commit each original packet without
    /// turning packet-local guest-write journals into one synthetic journal.
    pub(crate) fn compute_triangle_hot_color_chain_checkpoints(
        &mut self,
        extent: TriangleTargetExtent,
        resident_bytes: &[u8],
        dispatches: &[ComputeHotColorDispatch<'_>],
        checkpoint_dispatch_limits: &[usize],
    ) -> Result<Vec<Vec<u8>>, TrianglePipelineError> {
        let timing_total = compute_chain_timing_enabled().then(Instant::now);
        let mut timing_mark = timing_total;
        if dispatches.is_empty() {
            return Err(TrianglePipelineError::EmptyCoverageBatch);
        }
        validate_compute_color_checkpoints(dispatches.len(), checkpoint_dispatch_limits)?;
        validate_triangle_extent(extent)?;
        let limits = self.gpu.device.limits();
        let pixels = extent
            .width
            .checked_mul(extent.height)
            .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
        let expected_bytes = usize::try_from(pixels)
            .ok()
            .and_then(|count| count.checked_mul(2))
            .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
        if resident_bytes.len() != expected_bytes {
            return Err(TrianglePipelineError::ComputeColorTargetLength {
                expected: expected_bytes,
                actual: resident_bytes.len(),
            });
        }
        let target_words = pixels.div_ceil(2);
        let target_bytes = u64::from(target_words) * 4;
        if target_bytes > limits.max_buffer_size
            || target_bytes > u64::from(limits.max_storage_buffer_binding_size)
        {
            return Err(TrianglePipelineError::CoverageTooLarge);
        }

        if compute_gpu_timing_enabled() {
            let mut state_runs = Vec::new();
            let mut run_start = 0usize;
            while run_start < dispatches.len() {
                let mut run_end = run_start + 1;
                while run_end < dispatches.len()
                    && dispatches[run_end].tmem == dispatches[run_start].tmem
                    && dispatches[run_end].tile == dispatches[run_start].tile
                {
                    run_end += 1;
                }
                state_runs.push((
                    run_end - run_start,
                    dispatches[run_start..run_end]
                        .iter()
                        .map(|dispatch| dispatch.triangles.len())
                        .sum::<usize>(),
                ));
                run_start = run_end;
            }
            eprintln!(
                "[compute-state-runs] dispatches={} runs={} run(dispatches,draws)={state_runs:?}",
                dispatches.len(),
                state_runs.len(),
            );
        }

        let dispatch_ranges = [(0, dispatches.len())];
        let mut checkpoint_patches = vec![Vec::new(); checkpoint_dispatch_limits.len()];
        let mut checkpoint_output_count = 0u32;
        let mut prepared = Vec::with_capacity(dispatch_ranges.len());
        for (dispatch_start, dispatch_end) in dispatch_ranges {
            let batch_dispatches = &dispatches[dispatch_start..dispatch_end];
            let mut draw_count = 0usize;
            for dispatch in batch_dispatches {
                if dispatch.triangles.is_empty() {
                    return Err(TrianglePipelineError::EmptyCoverageBatch);
                }
                let dispatch_row_limit = dispatch.first_row.checked_add(dispatch.row_count).ok_or(
                    TrianglePipelineError::ComputeColorDispatchRows {
                        first_row: dispatch.first_row,
                        row_count: dispatch.row_count,
                        height: extent.height,
                    },
                )?;
                if dispatch.row_count == 0 || dispatch_row_limit > extent.height {
                    return Err(TrianglePipelineError::ComputeColorDispatchRows {
                        first_row: dispatch.first_row,
                        row_count: dispatch.row_count,
                        height: extent.height,
                    });
                }
                let dispatch_column_limit = dispatch
                    .first_column
                    .checked_add(dispatch.column_count)
                    .ok_or(TrianglePipelineError::ComputeColorDispatchColumns {
                        first_column: dispatch.first_column,
                        column_count: dispatch.column_count,
                        width: extent.width,
                    })?;
                if dispatch.column_count == 0 || dispatch_column_limit > extent.width {
                    return Err(TrianglePipelineError::ComputeColorDispatchColumns {
                        first_column: dispatch.first_column,
                        column_count: dispatch.column_count,
                        width: extent.width,
                    });
                }
                draw_count = draw_count
                    .checked_add(dispatch.triangles.len())
                    .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
            }
            let triangle_count = u32::try_from(draw_count)
                .map_err(|_| TrianglePipelineError::CoverageSizeOverflow)?;
            if triangle_count >= 0x8000_0000 {
                return Err(TrianglePipelineError::CoverageSizeOverflow);
            }
            let triangle_bytes = u64::from(triangle_count)
                .checked_mul(COMPUTE_COVERAGE_TRIANGLE_BYTES)
                .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
            let tmem_state_count = u64::try_from(batch_dispatches.len())
                .map_err(|_| TrianglePipelineError::CoverageSizeOverflow)?;
            if tmem_state_count > u64::from(u32::MAX >> 8) {
                return Err(TrianglePipelineError::CoverageSizeOverflow);
            }
            let tmem_bytes_size = tmem_state_count
                .checked_mul(TMEM_BYTE_WORDS as u64 * 4)
                .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
            let tmem_validity_size = tmem_state_count
                .checked_mul(TMEM_VALIDITY_WORDS as u64 * 4)
                .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
            let tile_bytes_size = tmem_state_count
                .checked_mul(TILE_BINDING_PARAMS_BYTES)
                .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
            let mut packed_triangles = Vec::with_capacity(triangle_bytes as usize);
            let mut tmem_bytes = Vec::with_capacity(tmem_bytes_size as usize);
            let mut tmem_validity = Vec::with_capacity(tmem_validity_size as usize);
            let mut tiles = Vec::with_capacity(tile_bytes_size as usize);
            let mut dispatch_triangle_ranges = Vec::with_capacity(batch_dispatches.len());
            let mut first_triangle_index = 0u32;
            for (state_index, dispatch) in batch_dispatches.iter().enumerate() {
                let state_index = u32::try_from(state_index)
                    .map_err(|_| TrianglePipelineError::CoverageSizeOverflow)?;
                for triangle in dispatch.triangles {
                    packed_triangles
                        .extend_from_slice(&triangle.storage_bytes_with_tmem_state(state_index));
                }
                let dispatch_triangle_count = u32::try_from(dispatch.triangles.len())
                    .map_err(|_| TrianglePipelineError::CoverageSizeOverflow)?;
                dispatch_triangle_ranges.push((
                    dispatch,
                    first_triangle_index,
                    dispatch_triangle_count,
                ));
                first_triangle_index = first_triangle_index
                    .checked_add(dispatch_triangle_count)
                    .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
                tmem_bytes.extend_from_slice(&dispatch.tmem.byte_words_bytes());
                tmem_validity.extend_from_slice(&dispatch.tmem.validity_words_bytes());
                tiles.extend_from_slice(&dispatch.tile.to_bytes());
            }
            let aligned_rectangles = extent.width.is_multiple_of(2)
                && dispatch_triangle_ranges.iter().all(|(dispatch, _, _)| {
                    dispatch.first_column.is_multiple_of(2)
                        && dispatch.column_count.is_multiple_of(2)
                });
            // Count first, then prefix-sum exact word-major storage. The
            // dispatch-major walk preserves painter order without testing
            // every candidate word against every dispatch.
            let scratch = &mut self.compute_hot_color_plan_scratch;
            scratch.event_counts.clear();
            scratch.event_counts.resize(target_words as usize, 0);
            scratch.touched.clear();
            scratch.touched.resize(target_words as usize, false);
            scratch.interval_words.clear();
            if scratch.checkpoint_words.len() < checkpoint_dispatch_limits.len() {
                scratch
                    .checkpoint_words
                    .resize_with(checkpoint_dispatch_limits.len(), Vec::new);
            }
            for words in &mut scratch.checkpoint_words[..checkpoint_dispatch_limits.len()] {
                words.clear();
            }
            for (local_dispatch, (dispatch, _, dispatch_triangle_count)) in
                dispatch_triangle_ranges.iter().enumerate()
            {
                for_each_compute_dispatch_word(
                    extent,
                    dispatch,
                    aligned_rectangles,
                    |target_word| {
                        let word = target_word as usize;
                        scratch.event_counts[word] = scratch.event_counts[word]
                            .checked_add(*dispatch_triangle_count)
                            .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
                        if !scratch.touched[word] {
                            scratch.touched[word] = true;
                            scratch.interval_words.push(target_word);
                        }
                        Ok(())
                    },
                )?;
                let dispatch_limit = dispatch_start + local_dispatch + 1;
                if let Ok(checkpoint) = checkpoint_dispatch_limits.binary_search(&dispatch_limit) {
                    for target_word in scratch.interval_words.drain(..) {
                        let word = target_word as usize;
                        scratch.event_counts[word] = scratch.event_counts[word]
                            .checked_add(1)
                            .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
                        scratch.touched[word] = false;
                        scratch.checkpoint_words[checkpoint].push(target_word);
                    }
                }
            }

            scratch.event_cursors.clear();
            scratch.event_cursors.reserve(scratch.event_counts.len());
            let mut event_count = 0u32;
            for &word_events in &scratch.event_counts {
                scratch.event_cursors.push(event_count);
                event_count = event_count
                    .checked_add(word_events)
                    .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
            }
            let mut work_triangle_indices = vec![0u32; event_count as usize];
            for (local_dispatch, (dispatch, first_triangle, dispatch_triangle_count)) in
                dispatch_triangle_ranges.iter().enumerate()
            {
                for_each_compute_dispatch_word(
                    extent,
                    dispatch,
                    aligned_rectangles,
                    |target_word| {
                        let cursor = &mut scratch.event_cursors[target_word as usize];
                        for triangle in *first_triangle..*first_triangle + *dispatch_triangle_count
                        {
                            work_triangle_indices[*cursor as usize] = triangle;
                            *cursor += 1;
                        }
                        Ok(())
                    },
                )?;
                let dispatch_limit = dispatch_start + local_dispatch + 1;
                if let Ok(checkpoint) = checkpoint_dispatch_limits.binary_search(&dispatch_limit) {
                    for &target_word in &scratch.checkpoint_words[checkpoint] {
                        if checkpoint_output_count >= 0x8000_0000 {
                            return Err(TrianglePipelineError::CoverageSizeOverflow);
                        }
                        let cursor = &mut scratch.event_cursors[target_word as usize];
                        work_triangle_indices[*cursor as usize] =
                            0x8000_0000 | checkpoint_output_count;
                        *cursor += 1;
                        checkpoint_patches[checkpoint].push((target_word, checkpoint_output_count));
                        checkpoint_output_count += 1;
                    }
                }
            }

            let mut work_items = Vec::new();
            let mut work_item_words = Vec::new();
            for (target_word, &word_events) in scratch.event_counts.iter().enumerate() {
                if word_events == 0 {
                    continue;
                }
                let first_event = scratch.event_cursors[target_word] - word_events;
                let target_word = u32::try_from(target_word)
                    .map_err(|_| TrianglePipelineError::CoverageSizeOverflow)?;
                for word in [target_word, first_event, word_events] {
                    work_items.extend_from_slice(&word.to_le_bytes());
                }
                work_item_words.push(target_word);
            }
            let word_count = u32::try_from(work_item_words.len())
                .map_err(|_| TrianglePipelineError::CoverageSizeOverflow)?;
            let status_bytes = u64::from(word_count) * 8;
            let work_item_bytes = work_items.len() as u64;
            let work_triangle_index_bytes = work_triangle_indices.len() as u64 * 4;
            let workgroups = word_count.div_ceil(64);
            if triangle_bytes > limits.max_buffer_size
                || triangle_bytes > u64::from(limits.max_storage_buffer_binding_size)
                || status_bytes > limits.max_buffer_size
                || status_bytes > u64::from(limits.max_storage_buffer_binding_size)
                || tmem_bytes_size > limits.max_buffer_size
                || tmem_bytes_size > u64::from(limits.max_storage_buffer_binding_size)
                || tmem_validity_size > limits.max_buffer_size
                || tmem_validity_size > u64::from(limits.max_storage_buffer_binding_size)
                || tile_bytes_size > limits.max_buffer_size
                || tile_bytes_size > u64::from(limits.max_storage_buffer_binding_size)
                || work_item_bytes > limits.max_buffer_size
                || work_item_bytes > u64::from(limits.max_storage_buffer_binding_size)
                || work_triangle_index_bytes > limits.max_buffer_size
                || work_triangle_index_bytes > u64::from(limits.max_storage_buffer_binding_size)
                || workgroups > limits.max_compute_workgroups_per_dimension
            {
                return Err(TrianglePipelineError::CoverageTooLarge);
            }
            let mut work_triangle_index_bytes =
                Vec::with_capacity(work_triangle_index_bytes as usize);
            for triangle_index in &work_triangle_indices {
                work_triangle_index_bytes.extend_from_slice(&triangle_index.to_le_bytes());
            }
            let mut params = Vec::with_capacity(32);
            for word in [
                extent.width,
                extent.height,
                pixels,
                triangle_count,
                word_count * 2,
                word_count,
                0,
                0,
            ] {
                params.extend_from_slice(&word.to_le_bytes());
            }
            prepared.push(PreparedComputeHotColorChainBatch {
                first_dispatch: dispatch_start,
                dispatch_count: batch_dispatches.len(),
                triangle_bytes,
                target_bytes,
                status_bytes,
                tmem_state_count,
                word_count,
                workgroups,
                draw_count,
                packed_triangles,
                params,
                tmem_bytes,
                tmem_validity,
                tiles,
                work_items,
                work_triangle_indices: work_triangle_index_bytes,
                work_item_words,
            });
        }
        let checkpoint_output_bytes = u64::from(checkpoint_output_count) * 4;
        let combined_status_bytes = prepared[0]
            .status_bytes
            .checked_add(checkpoint_output_bytes)
            .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
        if combined_status_bytes > limits.max_buffer_size
            || combined_status_bytes > u64::from(limits.max_storage_buffer_binding_size)
            || checkpoint_output_bytes > limits.max_buffer_size
        {
            return Err(TrianglePipelineError::CoverageTooLarge);
        }
        let timing_prepare = compute_chain_timing_lap(&mut timing_mark);

        for (index, batch) in prepared.iter().enumerate() {
            let replacement = self
                .compute_hot_color_buffers
                .get(index)
                .is_some_and(|buffers| {
                    !buffers.fits(
                        batch.triangle_bytes,
                        batch.target_bytes,
                        combined_status_bytes,
                        batch.tmem_state_count,
                        batch.work_items.len() as u64,
                        batch.work_triangle_indices.len() as u64,
                        checkpoint_output_bytes,
                    )
                });
            if index == self.compute_hot_color_buffers.len() || replacement {
                let compute_pipeline = self.compute_triangle_color_pipeline();
                let buffers = ComputeHotColorBuffers::new(
                    &self.gpu.device,
                    compute_pipeline,
                    batch.triangle_bytes,
                    batch.target_bytes,
                    combined_status_bytes,
                    batch.tmem_state_count,
                    batch.work_items.len() as u64,
                    batch.work_triangle_indices.len() as u64,
                    checkpoint_output_bytes,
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

        let chain_status_bytes = prepared
            .iter()
            .try_fold(0u64, |total, batch| total.checked_add(batch.status_bytes));
        let chain_status_bytes =
            chain_status_bytes.ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
        if self
            .compute_hot_color_chain_status_readback
            .as_ref()
            .is_none_or(|readback| readback.capacity < chain_status_bytes)
        {
            self.compute_hot_color_chain_status_readback = Some(ChainStatusReadback {
                capacity: chain_status_bytes,
                buffer: self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("fn64-compute-hot-color-chain-status-readback"),
                    size: chain_status_bytes,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                }),
            });
        }
        let timing_resources = compute_chain_timing_lap(&mut timing_mark);

        let mut padded_target = resident_bytes.to_vec();
        padded_target.resize(target_bytes as usize, 0);
        self.gpu
            .queue
            .write_buffer(&self.compute_hot_color_buffers[0].target, 0, &padded_target);
        for (index, batch) in prepared.iter().enumerate() {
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
                .write_buffer(&buffers.tmem_bytes, 0, &batch.tmem_bytes);
            self.gpu
                .queue
                .write_buffer(&buffers.tmem_validity, 0, &batch.tmem_validity);
            self.gpu.queue.write_buffer(&buffers.tile, 0, &batch.tiles);
        }
        let timing_uploads = compute_chain_timing_lap(&mut timing_mark);

        // One invocation retains exclusive ownership of its packed word for
        // the whole semantic chain. Explicit events preserve state and packet
        // order without cross-invocation target races.
        // Pool chain bind groups across frames, rebuilding only when underlying
        // buffer allocations change or the chain grows past the cached length.
        if self.compute_hot_color_chain_groups_generation
            != self.compute_hot_color_resource_generations
            || self.compute_hot_color_chain_groups.len() < prepared.len()
        {
            let shared_target = &self.compute_hot_color_buffers[0].target;
            let layout = self
                .compute_triangle_color_pipeline()
                .get_bind_group_layout(1);
            self.compute_hot_color_chain_groups.clear();
            self.compute_hot_color_chain_groups
                .reserve(self.compute_hot_color_buffers.len());
            for buffers in &self.compute_hot_color_buffers {
                self.compute_hot_color_chain_groups.push(
                    self.gpu
                        .device
                        .create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("fn64-compute-hot-color-chain-state-group"),
                            layout: &layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: buffers.triangle.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: buffers.params.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 3,
                                    resource: shared_target.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 4,
                                    resource: buffers.status.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 5,
                                    resource: buffers.work_items.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 6,
                                    resource: buffers.work_triangle_indices.as_entire_binding(),
                                },
                            ],
                        }),
                );
            }
            self.compute_hot_color_chain_groups_generation =
                self.compute_hot_color_resource_generations;
        }
        let timing_bind_groups = compute_chain_timing_lap(&mut timing_mark);

        let gpu_query_count = u32::try_from(prepared.len())
            .ok()
            .and_then(|count| count.checked_mul(2))
            .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
        let gpu_allocated_query_count = gpu_query_count
            .checked_add(2)
            .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
        let gpu_query_bytes = u64::from(gpu_allocated_query_count) * u64::from(wgpu::QUERY_SIZE);
        let gpu_queries = compute_gpu_timing_enabled().then(|| {
            let set = self.gpu.device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("fn64-compute-hot-color-chain-timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: gpu_allocated_query_count,
            });
            let resolve = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("fn64-compute-hot-color-chain-timestamp-resolve"),
                size: gpu_query_bytes,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let readback = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("fn64-compute-hot-color-chain-timestamp-readback"),
                size: gpu_query_bytes,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            (set, resolve, readback)
        });

        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-compute-hot-color-chain"),
            });
        for (index, batch) in prepared.iter().enumerate() {
            {
                let timestamp_writes =
                    gpu_queries
                        .as_ref()
                        .map(|(set, _, _)| wgpu::ComputePassTimestampWrites {
                            query_set: set,
                            beginning_of_pass_write_index: Some(index as u32 * 2 + 1),
                            end_of_pass_write_index: Some(index as u32 * 2 + 2),
                        });
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("fn64-compute-hot-color-chain-dispatch"),
                    timestamp_writes,
                });
                let buffers = &self.compute_hot_color_buffers[index];
                pass.set_pipeline(self.compute_triangle_color_pipeline());
                pass.set_bind_group(0, &buffers.tmem_group, &[]);
                pass.set_bind_group(1, &self.compute_hot_color_chain_groups[index], &[]);
                pass.dispatch_workgroups(batch.workgroups, 1, 1);
            }
        }
        encoder.copy_buffer_to_buffer(
            &self.compute_hot_color_buffers[0].status,
            prepared[0].status_bytes,
            &self.compute_hot_color_buffers[0].target_readback,
            0,
            checkpoint_output_bytes,
        );
        let chain_status_readback = &self
            .compute_hot_color_chain_status_readback
            .as_ref()
            .expect("non-empty chain has a status readback")
            .buffer;
        let mut status_offset = 0u64;
        for (index, batch) in prepared.iter().enumerate() {
            let buffers = &self.compute_hot_color_buffers[index];
            encoder.copy_buffer_to_buffer(
                &buffers.status,
                0,
                chain_status_readback,
                status_offset,
                batch.status_bytes,
            );
            status_offset += batch.status_bytes;
        }
        if let Some((set, resolve, readback)) = &gpu_queries {
            encoder.resolve_query_set(set, 0..gpu_allocated_query_count, resolve, 0);
            encoder.copy_buffer_to_buffer(resolve, 0, readback, 0, gpu_query_bytes);
        }
        let command_buffer = encoder.finish();
        let timing_encode = compute_chain_timing_lap(&mut timing_mark);
        let poll_timeout = self.gpu.poll_timeout();
        let _submission = self.gpu.queue.submit([command_buffer]);
        let timing_submit = compute_chain_timing_lap(&mut timing_mark);
        // Batch all required readbacks (status, checkpoint output, and optional
        // GPU timestamp queries) into one single map_and_read_prefixes poll,
        // removing the redundant wait_for_submission + separate timestamp polls.
        let mut readbacks = Vec::with_capacity(3);
        readbacks.push((chain_status_readback, chain_status_bytes));
        readbacks.push((
            &self.compute_hot_color_buffers[0].target_readback,
            checkpoint_output_bytes,
        ));
        if let Some((_, _, readback)) = &gpu_queries {
            readbacks.push((readback, gpu_query_bytes));
        }
        self.sync_wait_count += 1;
        let mut mapped = map_and_read_prefixes(&self.gpu.device, &readbacks, poll_timeout)?;
        let timing_wait = compute_chain_timing_lap(&mut timing_mark);
        if gpu_queries.is_some() {
            let bytes = mapped.remove(2);
            let resolved_timestamps = bytes
                .chunks_exact(wgpu::QUERY_SIZE as usize)
                .map(|word| u64::from_le_bytes(word.try_into().expect("eight timestamp bytes")))
                .collect::<Vec<_>>();
            let timestamps = &resolved_timestamps[1..gpu_query_count as usize + 1];
            let period_ns = f64::from(self.gpu.queue.get_timestamp_period());
            let dispatch_ms = timestamps
                .chunks_exact(2)
                .map(|pair| {
                    (pair[0] != 0 && pair[1] >= pair[0])
                        .then(|| (pair[1] - pair[0]) as f64 * period_ns / 1_000_000.0)
                })
                .collect::<Vec<_>>();
            let final_timestamp = *timestamps
                .last()
                .expect("non-empty timestamp query has a final value");
            let span_ms = (timestamps[0] != 0 && final_timestamp >= timestamps[0])
                .then(|| (final_timestamp - timestamps[0]) as f64 * period_ns / 1_000_000.0);
            let rows = prepared
                .iter()
                .zip(&dispatch_ms)
                .map(|(batch, elapsed_ms)| {
                    (
                        batch.draw_count,
                        u64::from(batch.word_count) * 2,
                        *elapsed_ms,
                    )
                })
                .collect::<Vec<_>>();
            let valid_sum_ms = dispatch_ms.iter().flatten().sum::<f64>();
            let invalid_dispatches = dispatch_ms
                .iter()
                .filter(|elapsed| elapsed.is_none())
                .count();
            eprintln!(
                "[compute-gpu-timing] semantic_dispatches={} passes={} period_ns={period_ns:.6} \
                 span_ms={span_ms:?} \
                 valid_sum_ms={valid_sum_ms:.3} invalid_dispatches={invalid_dispatches} \
                 dispatches(draws,pixels,ms)={rows:?}",
                dispatches.len(),
                prepared.len(),
            );
        }
        let timing_gpu_map = compute_chain_timing_lap(&mut timing_mark);
        let statuses = mapped.remove(0);
        let mut status_offset = 0usize;
        for batch in &prepared {
            let status_end = status_offset + batch.status_bytes as usize;
            if let Some((pixel, status)) = statuses[status_offset..status_end]
                .chunks_exact(4)
                .map(|word| u32::from_le_bytes(word.try_into().expect("four status bytes")))
                .enumerate()
                .find(|(_, status)| (*status & 0xff) != TMEM_SAMPLE_STATUS_OK)
            {
                let state_index = status >> 8;
                if state_index as usize >= batch.dispatch_count {
                    return Err(TrianglePipelineError::ComputeColorStatusState {
                        first_dispatch: batch.first_dispatch,
                        state_index,
                        state_count: batch.dispatch_count,
                    });
                }
                return Err(TrianglePipelineError::ComputeColorBatchTmemStatus {
                    batch: batch.first_dispatch + state_index as usize,
                    pixel: batch.work_item_words[pixel / 2] as usize * 2 + pixel % 2,
                    status: status & 0xff,
                });
            }
            status_offset = status_end;
        }
        let timing_status_map = compute_chain_timing_lap(&mut timing_mark);
        let checkpoint_words = mapped
            .pop()
            .expect("checkpoint output readback accompanies chain status");
        let outputs = reconstruct_compute_color_checkpoints(
            resident_bytes,
            &checkpoint_words,
            &checkpoint_patches,
        );
        let timing_target_map = compute_chain_timing_lap(&mut timing_mark);
        if let Some(started) = timing_total {
            eprintln!(
                "[compute-chain-timing] dispatches={} draws={} pixels={} \
                 prepare_ms={:.3} resources_ms={:.3} uploads_ms={:.3} bind_groups_ms={:.3} \
                 encode_ms={:.3} submit_ms={:.3} wait_ms={:.3} gpu_map_ms={:.3} status_map_ms={:.3} \
                 target_map_ms={:.3} total_ms={:.3}",
                dispatches.len(),
                dispatches
                    .iter()
                    .map(|dispatch| dispatch.triangles.len())
                    .sum::<usize>(),
                prepared
                    .iter()
                    .map(|batch| u64::from(batch.word_count) * 2)
                    .sum::<u64>(),
                timing_prepare.as_secs_f64() * 1_000.0,
                timing_resources.as_secs_f64() * 1_000.0,
                timing_uploads.as_secs_f64() * 1_000.0,
                timing_bind_groups.as_secs_f64() * 1_000.0,
                timing_encode.as_secs_f64() * 1_000.0,
                timing_submit.as_secs_f64() * 1_000.0,
                timing_wait.as_secs_f64() * 1_000.0,
                timing_gpu_map.as_secs_f64() * 1_000.0,
                timing_status_map.as_secs_f64() * 1_000.0,
                timing_target_map.as_secs_f64() * 1_000.0,
                started.elapsed().as_secs_f64() * 1_000.0,
            );
        }
        Ok(outputs)
    }
}

use std::sync::mpsc;

use super::super::params::validate_triangle_extent;
use super::super::readback::{map_and_read, CALLBACK_TIMEOUT, POLL_TIMEOUT};
use super::super::{
    ComputeRasterSample, TrianglePipelineError, TrianglePipelineRenderer, TriangleTargetExtent,
};
use super::{ComputeAttributePlane, ComputeCoverageTriangle, COMPUTE_COVERAGE_TRIANGLE_BYTES};
use crate::raw_dpc::triangle_span::AttributePlane;

impl ComputeCoverageTriangle {
    pub(in crate::targets::triangle_pipeline) fn set_test_attribute_planes(
        &mut self,
        planes: [AttributePlane; 7],
    ) {
        self.planes = planes.map(ComputeAttributePlane::from);
    }
}

impl TrianglePipelineRenderer {
    pub(crate) const fn compute_hot_color_resource_generations(&self) -> u64 {
        self.compute_hot_color_resource_generations
    }

    /// Runs the transport-only compute shader over an arbitrary packed
    /// RGBA16 target and returns exactly the guest-visible bytes. The GPU
    /// buffers are word-addressed, so a final two-byte pixel is zero-padded
    /// only for device transport and truncated after readback.
    pub fn round_trip_compute_raster_rgba16(
        &mut self,
        extent: TriangleTargetExtent,
        resident_bytes: &[u8],
    ) -> Result<Vec<u8>, TrianglePipelineError> {
        validate_triangle_extent(extent)?;
        let expected_bytes_u64 = u64::from(extent.width)
            .checked_mul(u64::from(extent.height))
            .and_then(|pixels| pixels.checked_mul(2))
            .ok_or(TrianglePipelineError::Rgba16TargetSizeOverflow {
                width: extent.width,
                height: extent.height,
            })?;
        let expected_bytes = usize::try_from(expected_bytes_u64).map_err(|_| {
            TrianglePipelineError::Rgba16TargetSizeOverflow {
                width: extent.width,
                height: extent.height,
            }
        })?;
        if resident_bytes.len() != expected_bytes {
            return Err(TrianglePipelineError::Rgba16TargetByteLength {
                expected: expected_bytes,
                actual: resident_bytes.len(),
            });
        }

        let transport_bytes = expected_bytes_u64
            .checked_add(3)
            .map(|bytes| bytes / 4 * 4)
            .ok_or(TrianglePipelineError::Rgba16TargetSizeOverflow {
                width: extent.width,
                height: extent.height,
            })?;
        let word_count = transport_bytes / 4;
        let workgroups = word_count.div_ceil(64);
        let limits = self.gpu.device.limits();
        if workgroups > u64::from(limits.max_compute_workgroups_per_dimension)
            || transport_bytes > limits.max_buffer_size
            || transport_bytes > u64::from(limits.max_storage_buffer_binding_size)
        {
            return Err(TrianglePipelineError::Rgba16TargetTooLarge {
                width: extent.width,
                height: extent.height,
            });
        }
        let mut padded = vec![0_u8; transport_bytes as usize];
        padded[..resident_bytes.len()].copy_from_slice(resident_bytes);

        let source = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-compute-raster-rgba16-round-trip-source"),
            size: transport_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let target = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-compute-raster-rgba16-round-trip-target"),
            size: transport_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-compute-raster-rgba16-round-trip-readback"),
            size: transport_bytes,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        self.gpu.queue.write_buffer(&source, 0, &padded);
        let bind_group = self
            .gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("fn64-compute-raster-rgba16-round-trip-bind-group"),
                layout: &self
                    .compute_raster_round_trip_pipeline
                    .get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: source.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: target.as_entire_binding(),
                    },
                ],
            });
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-compute-raster-rgba16-round-trip"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fn64-compute-raster-rgba16-round-trip"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.compute_raster_round_trip_pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.dispatch_workgroups(workgroups as u32, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&target, 0, &readback, 0, transport_bytes);
        let (callback_sender, callback_receiver) = mpsc::sync_channel(1);
        encoder.on_submitted_work_done(move || {
            let _ = callback_sender.try_send(());
        });
        let submission = self.gpu.queue.submit([encoder.finish()]);
        self.gpu
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(POLL_TIMEOUT),
            })
            .map_err(|error| TrianglePipelineError::ExactSubmissionWait(error.to_string()))?;
        callback_receiver
            .recv_timeout(CALLBACK_TIMEOUT)
            .map_err(|_| TrianglePipelineError::CompletionCallbackNotObserved)?;
        let mut output = map_and_read(&self.gpu.device, &readback)?;
        output.truncate(expected_bytes);
        Ok(output)
    }

    /// Evaluate the repository's eight-subsample raw-triangle coverage rule
    /// on the GPU. The output is triangle-major, then row-major pixels, with
    /// one `u32` count per pixel. This is a differential substrate only: it
    /// neither reads nor writes a color target and is not on production
    /// dispatch.
    pub fn compute_triangle_coverage(
        &mut self,
        extent: TriangleTargetExtent,
        triangles: &[ComputeCoverageTriangle],
    ) -> Result<Vec<u32>, TrianglePipelineError> {
        Ok(self
            .compute_triangle_samples(extent, triangles)?
            .into_iter()
            .map(|sample| sample.coverage)
            .collect())
    }

    /// Evaluate coverage and the first covered subsample used as the exact
    /// attribute-plane origin. Output ordering matches
    /// [`Self::compute_triangle_coverage`].
    pub fn compute_triangle_samples(
        &mut self,
        extent: TriangleTargetExtent,
        triangles: &[ComputeCoverageTriangle],
    ) -> Result<Vec<ComputeRasterSample>, TrianglePipelineError> {
        validate_triangle_extent(extent)?;
        if triangles.is_empty() {
            return Err(TrianglePipelineError::EmptyCoverageBatch);
        }
        let pixels = extent
            .width
            .checked_mul(extent.height)
            .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
        let triangle_count = u32::try_from(triangles.len())
            .map_err(|_| TrianglePipelineError::CoverageSizeOverflow)?;
        let output_words = pixels
            .checked_mul(triangle_count)
            .ok_or(TrianglePipelineError::CoverageSizeOverflow)?;
        let output_bytes = u64::from(output_words) * 72;
        let triangle_bytes = u64::from(triangle_count) * COMPUTE_COVERAGE_TRIANGLE_BYTES;
        let workgroups = output_words.div_ceil(64);
        let limits = self.gpu.device.limits();
        if workgroups > limits.max_compute_workgroups_per_dimension
            || output_bytes > limits.max_buffer_size
            || output_bytes > u64::from(limits.max_storage_buffer_binding_size)
            || triangle_bytes > limits.max_buffer_size
            || triangle_bytes > u64::from(limits.max_storage_buffer_binding_size)
        {
            return Err(TrianglePipelineError::CoverageTooLarge);
        }

        let mut packed_triangles = Vec::with_capacity(triangle_bytes as usize);
        for triangle in triangles {
            packed_triangles.extend_from_slice(&triangle.storage_bytes());
        }
        let word_count = pixels.div_ceil(2);
        let mut params = Vec::with_capacity(32);
        for word in [
            extent.width,
            extent.height,
            pixels,
            triangle_count,
            0,
            word_count,
            0,
            0,
        ] {
            params.extend_from_slice(&word.to_le_bytes());
        }
        let triangle_buffer = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-compute-triangle-coverage-edges"),
            size: triangle_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let params_buffer = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-compute-triangle-coverage-params"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let output_buffer = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-compute-triangle-coverage-output"),
            size: output_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-compute-triangle-coverage-readback"),
            size: output_bytes,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        self.gpu
            .queue
            .write_buffer(&triangle_buffer, 0, &packed_triangles);
        self.gpu.queue.write_buffer(&params_buffer, 0, &params);
        let bind_group = self
            .gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("fn64-compute-triangle-coverage-bind-group"),
                layout: &self
                    .compute_triangle_coverage_pipeline
                    .get_bind_group_layout(1),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: triangle_buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: params_buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: output_buffer.as_entire_binding(),
                    },
                ],
            });
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-compute-triangle-coverage"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fn64-compute-triangle-coverage"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.compute_triangle_coverage_pipeline);
            pass.set_bind_group(1, &bind_group, &[]);
            pass.dispatch_workgroups(workgroups, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&output_buffer, 0, &readback, 0, output_bytes);
        let (callback_sender, callback_receiver) = mpsc::sync_channel(1);
        encoder.on_submitted_work_done(move || {
            let _ = callback_sender.try_send(());
        });
        let submission = self.gpu.queue.submit([encoder.finish()]);
        self.gpu
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(POLL_TIMEOUT),
            })
            .map_err(|error| TrianglePipelineError::ExactSubmissionWait(error.to_string()))?;
        callback_receiver
            .recv_timeout(CALLBACK_TIMEOUT)
            .map_err(|_| TrianglePipelineError::CompletionCallbackNotObserved)?;
        let bytes = map_and_read(&self.gpu.device, &readback)?;
        Ok(bytes
            .chunks_exact(72)
            .map(|sample| {
                let word = |index: usize| {
                    u32::from_le_bytes(
                        sample[index * 4..index * 4 + 4]
                            .try_into()
                            .expect("four compute sample bytes"),
                    )
                };
                let coverage = word(0);
                let delta_y_eighth = word(1) as i32;
                let delta_x_q16 = i64::from(word(2)) | (i64::from(word(3) as i32) << 32);
                let plane_values = core::array::from_fn(|plane| {
                    let low = word(4 + plane * 2);
                    let high = word(5 + plane * 2) as i32;
                    i64::from(low) | (i64::from(high) << 32)
                });
                ComputeRasterSample {
                    coverage,
                    attribute_sample: (coverage != 0).then_some((delta_y_eighth, delta_x_q16)),
                    plane_values: (coverage != 0).then_some(plane_values),
                }
            })
            .collect())
    }
}

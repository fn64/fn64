use std::sync::mpsc;
use std::time::Duration;

use super::fixture_upload::FixtureLayout;
use super::params::validate_triangle_extent;
use super::submit::{FixturePipelineKind, FixtureRunTargets};
use super::{
    TriangleFixture, TrianglePipelineError, TrianglePipelineRenderer, TriangleTargetExtent,
    COLOR_FORMAT, DEPTH_FORMAT, STATUS_FORMAT,
};

pub(super) const CALLBACK_TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(test)]
pub(super) fn wait_for_submission_with<F>(
    timeout: Duration,
    poll_fn: F,
) -> Result<(), TrianglePipelineError>
where
    F: FnOnce(Duration) -> Result<wgpu::PollStatus, wgpu::PollError>,
{
    poll_fn(timeout)
        .map(|_| ())
        .map_err(|error| TrianglePipelineError::ExactSubmissionWait(error.to_string()))
}

#[cfg(all(test, feature = "host-gpu-tests"))]
pub(super) fn wait_for_submission(
    device: &wgpu::Device,
    submission: wgpu::SubmissionIndex,
    timeout: Duration,
) -> Result<(), TrianglePipelineError> {
    wait_for_submission_with(timeout, |budget| {
        device.poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(budget),
        })
    })
}

pub(super) struct ReadbackResourcePool {
    extent: TriangleTargetExtent,
    status_texture: wgpu::Texture,
    status_view: wgpu::TextureView,
    color_readback: wgpu::Buffer,
    depth_readback: wgpu::Buffer,
    status_readback: wgpu::Buffer,
    snapshot: wgpu::Buffer,
}

impl ReadbackResourcePool {
    fn new(
        device: &wgpu::Device,
        extent: TriangleTargetExtent,
        padded_bytes_per_row: u32,
    ) -> Self {
        let byte_size = u64::from(padded_bytes_per_row) * u64::from(extent.height);
        let status_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64-triangle-pipeline-tmem-sample-status"),
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: STATUS_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let status_view = status_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let color_readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-color-readback"),
            size: byte_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let depth_readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-depth-readback"),
            size: byte_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let status_readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-tmem-sample-status-readback"),
            size: byte_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let snapshot = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-triangle-pipeline-framebuffer-color-snapshot"),
            size: byte_size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            extent,
            status_texture,
            status_view,
            color_readback,
            depth_readback,
            status_readback,
            snapshot,
        }
    }
}

pub(super) enum TriangleReadbackMode {
    Full,
    #[cfg(all(test, feature = "host-gpu-tests"))]
    Presentation,
}

struct TriangleAttachmentReadback {
    color_rgba8: Vec<u8>,
    depth_f32: Option<Vec<f32>>,
    tmem_sample_status: Vec<u32>,
}

pub struct InFlightTriangleDraw<'renderer> {
    renderer: &'renderer mut TrianglePipelineRenderer,
    extent: TriangleTargetExtent,
    padded_bytes_per_row: u32,
    color_readback: wgpu::Buffer,
    depth_readback: Option<wgpu::Buffer>,
    status_readback: wgpu::Buffer,
    callback_receiver: mpsc::Receiver<()>,
}

/// Readback: RGBA8 color bytes (`Rgba8Unorm`), per-pixel depth as `f32`
/// (`Depth32Float`), and per-pixel `tmem_sample.wgsl`
/// `TMEM_SAMPLE_STATUS_*` codes (red byte of `Rgba8Unorm`) -- row-major, `extent.width *
/// extent.height` pixels each. `tmem_sample_status` is the observable
/// shader-failure-status channel (card audit repair): every fragment this
/// draw covered wrote its own status here, so a caller can distinguish
/// `TMEM_SAMPLE_STATUS_OK` everywhere from any fragment reporting a named
/// sampling failure, without guessing from the color alone.
pub struct TriangleDrawOutput {
    pub extent: TriangleTargetExtent,
    pub color_rgba8: Vec<u8>,
    pub depth_f32: Vec<f32>,
    pub tmem_sample_status: Vec<u32>,
}

impl InFlightTriangleDraw<'_> {
    pub fn complete(self) -> Result<TriangleDrawOutput, TrianglePipelineError> {
        let extent = self.extent;
        let output = self.read_attachments()?;
        Ok(TriangleDrawOutput {
            extent,
            color_rgba8: output.color_rgba8,
            depth_f32: output
                .depth_f32
                .expect("full triangle readback includes depth"),
            tmem_sample_status: output.tmem_sample_status,
        })
    }

    fn read_attachments(self) -> Result<TriangleAttachmentReadback, TrianglePipelineError> {
        let poll_timeout = self.renderer.gpu.poll_timeout();
        // Batch all readback buffer maps into one single device.poll(Wait)
        // instead of four sequential stalls (wait_for_submission + 3 map_and_read).
        let mut buffers: Vec<(&wgpu::Buffer, u64)> = Vec::with_capacity(3);
        buffers.push((&self.color_readback, self.color_readback.size()));
        if let Some(depth_buf) = &self.depth_readback {
            buffers.push((depth_buf, depth_buf.size()));
        }
        buffers.push((&self.status_readback, self.status_readback.size()));
        self.renderer.sync_wait_count += 1;
        let mut mapped = match map_and_read_prefixes(&self.renderer.gpu.device, &buffers, poll_timeout)
        {
            Ok(mapped) => mapped,
            Err(err) => {
                // Drop the readback pool on error so a still-mapped or pending
                // buffer can never poison a subsequent draw.
                self.renderer.readback_pool = None;
                return Err(err);
            }
        };
        if self.callback_receiver.recv_timeout(CALLBACK_TIMEOUT).is_err() {
            self.renderer.readback_pool = None;
            return Err(TrianglePipelineError::CompletionCallbackNotObserved);
        }

        let color_padded = mapped.remove(0);
        let depth_padded = self.depth_readback.as_ref().map(|_| mapped.remove(0));
        let status_padded = mapped.remove(0);

        if let Some(poisoned) = self.renderer.poisoned() {
            return Err(poisoned);
        }

        let unpadded_bytes_per_row = self.extent.width as usize * 4;
        let color_rgba8 = strip_row_padding(
            &color_padded,
            self.padded_bytes_per_row as usize,
            unpadded_bytes_per_row,
            self.extent.height as usize,
        );
        let status_bytes = strip_row_padding(
            &status_padded,
            self.padded_bytes_per_row as usize,
            unpadded_bytes_per_row,
            self.extent.height as usize,
        );

        let depth_f32 = depth_padded.map(|padded| {
            let bytes = strip_row_padding(
                &padded,
                self.padded_bytes_per_row as usize,
                unpadded_bytes_per_row,
                self.extent.height as usize,
            );
            bytes
                .chunks_exact(4)
                .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
                .collect()
        });
        let mut tmem_sample_status = Vec::with_capacity(status_bytes.len() / 4);
        for chunk in status_bytes.chunks_exact(4) {
            tmem_sample_status.push(u32::from(chunk[0]));
        }

        Ok(TriangleAttachmentReadback {
            color_rgba8,
            depth_f32,
            tmem_sample_status,
        })
    }
}

pub(super) fn strip_row_padding(
    padded: &[u8],
    padded_bytes_per_row: usize,
    unpadded_bytes_per_row: usize,
    height: usize,
) -> Vec<u8> {
    let mut output = Vec::with_capacity(unpadded_bytes_per_row * height);
    for row in 0..height {
        let start = row * padded_bytes_per_row;
        output.extend_from_slice(&padded[start..start + unpadded_bytes_per_row]);
    }
    output
}

pub(super) fn map_and_read(
    device: &wgpu::Device,
    buffer: &wgpu::Buffer,
    poll_timeout: Duration,
) -> Result<Vec<u8>, TrianglePipelineError> {
    map_and_read_prefix(device, buffer, buffer.size(), poll_timeout)
}

pub(super) fn map_and_read_prefix(
    device: &wgpu::Device,
    buffer: &wgpu::Buffer,
    bytes: u64,
    poll_timeout: Duration,
) -> Result<Vec<u8>, TrianglePipelineError> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let slice = buffer.slice(..bytes);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = sender.try_send(result);
    });
    device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(poll_timeout),
        })
        .map_err(|error| TrianglePipelineError::Readback(error.to_string()))?;
    receiver
        .recv_timeout(CALLBACK_TIMEOUT)
        .map_err(|_| TrianglePipelineError::Readback("map callback timeout".into()))?
        .map_err(|error| TrianglePipelineError::Readback(error.to_string()))?;
    let mapped = slice
        .get_mapped_range()
        .map_err(|error| TrianglePipelineError::Readback(error.to_string()))?;
    let output = mapped.to_vec();
    drop(mapped);
    buffer.unmap();
    Ok(output)
}

pub(super) fn map_and_read_prefixes(
    device: &wgpu::Device,
    buffers: &[(&wgpu::Buffer, u64)],
    poll_timeout: Duration,
) -> Result<Vec<Vec<u8>>, TrianglePipelineError> {
    let mut receivers = Vec::with_capacity(buffers.len());
    for &(buffer, bytes) in buffers {
        let (sender, receiver) = mpsc::sync_channel(1);
        buffer
            .slice(..bytes)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.try_send(result);
            });
        receivers.push(receiver);
    }
    if let Err(error) = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(poll_timeout),
    }) {
        for &(buffer, _) in buffers {
            buffer.unmap();
        }
        return Err(TrianglePipelineError::Readback(error.to_string()));
    }
    let mut outputs = Vec::with_capacity(buffers.len());
    for (idx, ((buffer, bytes), receiver)) in buffers.iter().zip(receivers).enumerate() {
        let map_res = match receiver.recv_timeout(CALLBACK_TIMEOUT) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(TrianglePipelineError::Readback(error.to_string())),
            Err(_) => Err(TrianglePipelineError::Readback(
                "map callback timeout".into(),
            )),
        };
        if let Err(err) = map_res {
            for &(rem, _) in &buffers[idx..] {
                rem.unmap();
            }
            return Err(err);
        }
        let slice = buffer.slice(..*bytes);
        let mapped = match slice.get_mapped_range() {
            Ok(mapped) => mapped,
            Err(error) => {
                for &(rem, _) in &buffers[idx..] {
                    rem.unmap();
                }
                return Err(TrianglePipelineError::Readback(error.to_string()));
            }
        };
        outputs.push(mapped.to_vec());
        drop(mapped);
        buffer.unmap();
    }
    Ok(outputs)
}

impl TrianglePipelineRenderer {
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn draw_presentation_color_and_status(
        &mut self,
        fixtures: &[TriangleFixture],
    ) -> Result<(Vec<u8>, Vec<u32>), TrianglePipelineError> {
        let output = self
            .submit_with_readback(fixtures, TriangleReadbackMode::Presentation)?
            .read_attachments()?;
        Ok((output.color_rgba8, output.tmem_sample_status))
    }

    pub(super) fn submit_with_readback(
        &mut self,
        fixtures: &[TriangleFixture],
        readback: TriangleReadbackMode,
    ) -> Result<InFlightTriangleDraw<'_>, TrianglePipelineError> {
        assert!(
            !fixtures.is_empty(),
            "submit_triangles requires at least one fixture"
        );
        if let Some(poisoned) = self.poisoned() {
            return Err(poisoned);
        }

        let extent = fixtures[0].extent;
        for fixture in fixtures {
            validate_triangle_extent(fixture.extent)?;
            if fixture.extent != extent {
                return Err(TrianglePipelineError::MixedExtent {
                    first: extent,
                    other: fixture.extent,
                });
            }
        }
        // wgpu's `copy_texture_to_buffer` requires each row to start at a
        // `COPY_BYTES_PER_ROW_ALIGNMENT`-aligned offset; this slice's 8x8/
        // 16x16 fixed targets (port card §3) have an unaligned natural row
        // stride (e.g. 8 pixels * 4 bytes = 32), so the readback buffers use
        // a padded stride and `complete()` strips the padding back out. The
        // framebuffer-color snapshot buffer (Slice B) reuses this exact
        // padded stride, in words, so the WGSL side and the host side never
        // have two independent notions of "row width" (row-stride
        // correctness fix).
        let unpadded_bytes_per_row = extent.width * 4;
        let padded_bytes_per_row = unpadded_bytes_per_row
            .div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let row_stride_words = padded_bytes_per_row / 4;

        let layout = FixtureLayout::new(&self.gpu.device.limits());
        self.fixture_upload
            .upload(&layout, &self.gpu, fixtures, row_stride_words, false);

        let (color_texture, depth_texture, seeded_color, retained_depth) = match &self.geometry_span
        {
            Some(target) => {
                assert!(
                    !target.presentation,
                    "single-sample draws cannot follow a presentation raster in one geometry span"
                );
                if target.extent != extent {
                    return Err(TrianglePipelineError::MixedExtent {
                        first: target.extent,
                        other: extent,
                    });
                }
                (
                    target.color.clone(),
                    target.depth.clone(),
                    true,
                    target.draws > 0,
                )
            }
            None => (
                self.triangle_attachment(extent, COLOR_FORMAT, false),
                self.triangle_attachment(extent, DEPTH_FORMAT, false),
                false,
                false,
            ),
        };
        let color_view = color_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let depth_view = depth_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let needs_pool = self
            .readback_pool
            .as_ref()
            .is_none_or(|pool| pool.extent != extent);
        if needs_pool {
            self.readback_pool = Some(ReadbackResourcePool::new(
                &self.gpu.device,
                extent,
                padded_bytes_per_row,
            ));
        }
        let pool = self
            .readback_pool
            .as_ref()
            .expect("readback pool was just ensured");
        let status_texture = pool.status_texture.clone();
        let status_view = pool.status_view.clone();
        let color_readback = pool.color_readback.clone();
        let depth_readback = matches!(readback, TriangleReadbackMode::Full)
            .then(|| pool.depth_readback.clone());
        let status_readback = pool.status_readback.clone();
        let snapshot = fixtures
            .iter()
            .any(|draw| draw.blend_params.reads_framebuffer_color)
            .then(|| pool.snapshot.clone());

        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-triangle-pipeline-submit"),
            });

        // Framebuffer-blend Slice B: partition the draws into maximal
        // contiguous runs, one render pass per run, with every
        // framebuffer-color-reading fixture a singleton run of its own (see
        // `split_fixture_runs`'s own doc) -- a reading fixture must snapshot
        // the color attachment *after* every earlier-ordered draw has landed
        // and *before* its own draw runs, impossible within an
        // already-open pass. Every fixture still shares the one clear (only
        // the first run clears; every later run uses `LoadOp::Load` on all
        // three attachments) and the one final readback below, exactly as
        // the prior single-pass code did -- only the number of passes that
        // produced the color texture's content changes, not how it is read
        // back.
        // Copies and reading passes are encoded in order. Each pass finishes
        // reading the scratch buffer before the following copy may overwrite it.
        self.encode_pending_span_clear(&mut encoder, &color_view);
        // Kept alive until `encoder.finish()`.
        let _bind_groups = self.encode_fixture_runs(
            &mut encoder,
            fixtures,
            &layout,
            FixtureRunTargets {
                color_texture: &color_texture,
                color_view: &color_view,
                resolve_view: None,
                depth_view: &depth_view,
                status_view: &status_view,
                pipeline_kind: FixturePipelineKind::ExactSingleSample,
                hd_bind_groups: None,
                snapshot: snapshot.as_ref(),
                padded_bytes_per_row,
                clear_color: !seeded_color,
                clear_depth: !retained_depth,
            },
        );

        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &color_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &color_readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(extent.height),
                },
            },
            wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
        );
        if let Some(depth_readback) = &depth_readback {
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &depth_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: depth_readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded_bytes_per_row),
                        rows_per_image: Some(extent.height),
                    },
                },
                wgpu::Extent3d {
                    width: extent.width,
                    height: extent.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &status_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &status_readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(extent.height),
                },
            },
            wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
        );
        let (callback_sender, callback_receiver) = mpsc::sync_channel(1);
        encoder.on_submitted_work_done(move || {
            let _ = callback_sender.try_send(());
        });
        let _submission = self.gpu.queue.submit([encoder.finish()]);

        if let Some(span) = &mut self.geometry_span {
            span.draws += fixtures.len();
        }
        Ok(InFlightTriangleDraw {
            renderer: self,
            extent,
            padded_bytes_per_row,
            color_readback,
            depth_readback,
            status_readback,
            callback_receiver,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::adapter_selection::{
        poll_timeout_for_device_type, HARDWARE_POLL_TIMEOUT, SOFTWARE_ADAPTER_POLL_TIMEOUT,
    };

    #[test]
    fn slow_software_adapter_submission_exceeding_hardware_budget_succeeds_within_cpu_budget() {
        let simulated_lavapipe_wait = HARDWARE_POLL_TIMEOUT + Duration::from_secs(5);
        assert!(simulated_lavapipe_wait < SOFTWARE_ADAPTER_POLL_TIMEOUT);

        // Under the strict hardware budget, a 15 s submission times out loudly.
        let hardware_result =
            wait_for_submission_with(poll_timeout_for_device_type(wgpu::DeviceType::DiscreteGpu), |budget| {
                if budget < simulated_lavapipe_wait {
                    Err(wgpu::PollError::Timeout)
                } else {
                    Ok(wgpu::PollStatus::QueueEmpty)
                }
            });
        assert!(
            matches!(hardware_result, Err(TrianglePipelineError::ExactSubmissionWait(_))),
            "hardware adapter must fail loudly when a submission exceeds its 10 s budget: {hardware_result:?}"
        );

        // Under the software CPU adapter budget (Lavapipe/llvmpipe), the same
        // 15 s deferred-JIT submission completes cleanly without a false timeout.
        let mut observed_budget = None;
        let software_result =
            wait_for_submission_with(poll_timeout_for_device_type(wgpu::DeviceType::Cpu), |budget| {
                observed_budget = Some(budget);
                if budget < simulated_lavapipe_wait {
                    Err(wgpu::PollError::Timeout)
                } else {
                    Ok(wgpu::PollStatus::QueueEmpty)
                }
            });
        assert_eq!(observed_budget, Some(SOFTWARE_ADAPTER_POLL_TIMEOUT));
        assert!(
            software_result.is_ok(),
            "software CPU adapter must accommodate >10 s deferred-JIT wait: {software_result:?}"
        );
    }

    #[test]
    fn genuine_hang_fails_loudly_without_silent_retry_on_every_adapter_class() {
        for device_type in [wgpu::DeviceType::DiscreteGpu, wgpu::DeviceType::Cpu] {
            let mut polls = 0usize;
            let result =
                wait_for_submission_with(poll_timeout_for_device_type(device_type), |_| {
                    polls += 1;
                    Err(wgpu::PollError::Timeout)
                });
            assert_eq!(
                polls, 1,
                "submission wait must never silently retry a genuine timeout on {device_type:?}"
            );
            assert!(
                matches!(result, Err(TrianglePipelineError::ExactSubmissionWait(msg)) if msg.contains("timed out")),
                "genuine hang on {device_type:?} must surface ExactSubmissionWait loudly"
            );
        }
    }
}

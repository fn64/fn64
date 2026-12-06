//! Cached presenter for the shell's original-aspect and zoom-to-fill policies.
//!
//! A fit derived from the uploaded texture extent is a square-pixel
//! assumption, but an N64 VI field's sample dimensions do not define its
//! display aspect: for example, a 639x237 field is still presented as the
//! original 4:3 picture. This presenter samples the unchanged uploaded field
//! into either a centered 4:3 viewport or the complete surface when the
//! player explicitly enables zoom-to-fill. GPU objects are retained across
//! frames; only a [`Presenter`] buffer resize, which replaces the sampled
//! texture, rebuilds the two display-filter bind groups.

use crate::present::{PresentError, PresentOutcome, Presenter};
use crate::video_config::{DisplayFilter, VideoConfig};

const SHADER: &str = r#"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    // The three fullscreen-triangle vertices stay explicit rather than
    // indexed out of a function-local array: runtime indexing into one is a
    // portability hazard across shader backends, and three cases cost
    // nothing.
    var position: vec2<f32>;
    switch index {
        case 0u: { position = vec2<f32>(-1.0, -1.0); }
        case 1u: { position = vec2<f32>( 3.0, -1.0); }
        default: { position = vec2<f32>(-1.0,  3.0); }
    }
    var output: VertexOutput;
    output.position = vec4<f32>(position, 0.0, 1.0);
    output.uv = position * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5, 0.5);
    return output;
}

@group(0) @binding(0) var frame: texture_2d<f32>;
@group(0) @binding(1) var frame_sampler: sampler;

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return textureSample(frame, frame_sampler, input.uv);
}
"#;

#[cfg(test)]
mod tests {
    use super::{presentation_viewport, PresentationViewport, SHADER};
    use crate::video_config::FrameShape;

    #[test]
    fn presentation_shader_validates_with_the_shipped_naga_line() {
        let module = naga::front::wgsl::parse_str(SHADER).expect("presentation WGSL parses");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("presentation WGSL validates under the naga wgpu 30 ships");
    }

    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn display_filter_samples_the_same_two_texels_on_gpu() {
        use crate::present::pollster_block_on;
        use crate::video_config::DisplayFilter::{Sharp, Smooth};
        use std::time::Duration;

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster_block_on(instance.request_adapter(&Default::default()))
            .expect("host graphics adapter");
        let (device, queue) = pollster_block_on(adapter.request_device(&Default::default()))
            .expect("host graphics device");
        let surface_format = wgpu::TextureFormat::Bgra8UnormSrgb;
        let texture = |width, format, usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        let source = texture(
            2,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        queue.write_texture(
            source.as_image_copy(),
            &[0, 144, 178, 255, 255, 144, 178, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(1),
            },
            source.size(),
        );
        let output = texture(
            4,
            surface_format,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let view = output.create_view(&Default::default());
        let mut renderer = super::FramePresenter::from_texture(&device, &source, surface_format);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 3 * 256,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        for (i, filter) in [Sharp, Smooth, Sharp].into_iter().enumerate() {
            renderer.encode(
                &mut encoder,
                &view,
                presentation_viewport((4, 1), FrameShape::Stretch),
                filter,
            );
            encoder.copy_texture_to_buffer(
                output.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: i as u64 * 256,
                        bytes_per_row: Some(256),
                        rows_per_image: Some(1),
                    },
                },
                output.size(),
            );
        }
        queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
        let timeout = Duration::from_secs(10);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let data = readback.slice(..).get_mapped_range().unwrap();
        let reds = |row: usize| [0, 1, 2, 3].map(|x| data[row * 256 + 4 * x + 2]);
        // Opaque black/white endpoints alone would pass even with a missing sRGB encode.
        for row in 0..3 {
            for pixel in data[row * 256..row * 256 + 16].chunks_exact(4) {
                assert_eq!([pixel[0], pixel[1], pixel[3]], [178, 144, 255]);
            }
        }
        let info = adapter.get_info();
        eprintln!(
            "{} ({:?}) sharp={:?} smooth={:?}",
            info.name,
            info.backend,
            reds(0),
            reds(1)
        );
        assert_eq!(reds(0), [0, 0, 255, 255]);
        assert_eq!(reds(2), reds(0));
        let [black, quarter, three_quarters, white] = reds(1);
        assert_eq!([black, white], [0, 255]);
        // Linear-light 1/4 and 3/4 become approximately 137 and 225 in sRGB.
        assert!(
            (135..=139).contains(&quarter) && (223..=227).contains(&three_quarters),
            "{:?}",
            reds(1)
        );
    }

    #[test]
    fn wide_game_camera_fits_its_own_aspect_even_on_ultrawide_screens() {
        assert_eq!(
            presentation_viewport((1920, 1080), FrameShape::Widescreen),
            PresentationViewport {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(
            presentation_viewport((2560, 1080), FrameShape::Widescreen),
            PresentationViewport {
                x: 320,
                y: 0,
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(
            presentation_viewport((960, 720), FrameShape::Widescreen),
            PresentationViewport {
                x: 0,
                y: 90,
                width: 960,
                height: 540
            }
        );
    }

    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn screenshot_reads_the_game_viewport_at_both_camera_aspects() {
        use crate::present::pollster_block_on;
        use crate::video_config::{CameraAspect, DisplayFilter, VideoConfig};
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster_block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster_block_on(adapter.request_device(&Default::default())).unwrap();
        let source = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let markers = [
            [32, 144, 178, 255],
            [200, 35, 50, 255],
            [17, 91, 153, 255],
            [93, 177, 23, 255],
        ];
        queue.write_texture(
            source.as_image_copy(),
            &markers.concat(),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(2),
            },
            source.size(),
        );
        for format in [
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ] {
            let mut renderer = super::FramePresenter::from_texture(&device, &source, format);
            for (camera, width) in [(CameraAspect::Original, 24), (CameraAspect::Widescreen, 32)] {
                let mut video = VideoConfig {
                    field_camera: camera,
                    ..VideoConfig::default()
                };
                let shot = renderer
                    .read_game_viewport(&device, &queue, (32, 18), &video)
                    .unwrap();
                assert_eq!((shot.width, shot.height), (width, 18));
                for y in 0..18 {
                    for x in 0..width {
                        let offset = ((y * width + x) * 4) as usize;
                        let marker = usize::from(y >= 9) * 2 + usize::from(x >= width / 2);
                        assert_eq!(shot.rgba[offset..offset + 4], markers[marker]);
                    }
                }
                video.display_filter = DisplayFilter::Smooth;
                let smooth = renderer
                    .read_game_viewport(&device, &queue, (32, 18), &video)
                    .unwrap();
                let middle = ((width / 2 - 1) * 4) as usize;
                assert!(smooth.rgba[middle] > markers[0][0] && smooth.rgba[middle] < markers[1][0]);
                assert_eq!(&smooth.rgba[..4], &markers[0]);
            }
        }
    }

    #[test]
    fn original_policy_ignores_wide_vi_sample_geometry() {
        // WM2000's observed source field is 639x237 at this seam. Source
        // dimensions deliberately are not an input: they describe samples,
        // while this function owns host display geometry.
        assert_eq!(
            presentation_viewport((1280, 720), FrameShape::Original),
            PresentationViewport {
                x: 160,
                y: 0,
                width: 960,
                height: 720,
            }
        );
    }

    #[test]
    fn original_policy_letterboxes_portrait_surfaces_at_four_by_three() {
        assert_eq!(
            presentation_viewport((600, 800), FrameShape::Original),
            PresentationViewport {
                x: 0,
                y: 175,
                width: 600,
                height: 450,
            }
        );
    }

    #[test]
    fn zoom_fill_still_uses_the_complete_surface() {
        assert_eq!(
            presentation_viewport((1280, 720), FrameShape::Stretch),
            PresentationViewport {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            }
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationViewport {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Derive host composition bounds without consulting the VI sample extent.
///
/// The default is the original N64 4:3 display aspect. Zoom-fill deliberately
/// occupies the complete surface and therefore retains its existing stretch
/// semantics. Inputs are clamped because winit can transiently report a zero
/// dimension while a window is minimized.
pub fn presentation_viewport(
    surface_size: (u32, u32),
    shape: crate::video_config::FrameShape,
) -> PresentationViewport {
    use crate::video_config::FrameShape;
    let (surface_width, surface_height) = (surface_size.0.max(1), surface_size.1.max(1));
    if shape == FrameShape::Stretch {
        return PresentationViewport {
            x: 0,
            y: 0,
            width: surface_width,
            height: surface_height,
        };
    }

    let (n, d) = if shape == FrameShape::Widescreen {
        (16u64, 9u64)
    } else {
        (4, 3)
    };
    let (sw, sh) = (u64::from(surface_width), u64::from(surface_height));
    let (width, height) = if sw * d >= sh * n {
        ((sh * n / d) as u32, surface_height)
    } else {
        (surface_width, (sw * d / n) as u32)
    };
    let height = height.max(1);
    PresentationViewport {
        x: (surface_width - width) / 2,
        y: (surface_height - height) / 2,
        width,
        height,
    }
}

pub struct FramePresenter {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    samplers: [wgpu::Sampler; 2],
    bind_groups: [wgpu::BindGroup; 2],
    texture_extent: wgpu::Extent3d,
    surface_format: wgpu::TextureFormat,
}

pub struct GameScreenshot {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl FramePresenter {
    pub fn new(presenter: &Presenter) -> Self {
        Self::from_texture(
            presenter.device(),
            presenter.texture(),
            presenter.surface_texture_format(),
        )
    }

    fn from_texture(
        device: &wgpu::Device,
        texture: &wgpu::Texture,
        surface_format: wgpu::TextureFormat,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fn64 frame presentation shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64 frame presentation bind group layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let samplers = [wgpu::FilterMode::Nearest, wgpu::FilterMode::Linear].map(|filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("fn64 frame presentation sampler"),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: filter,
                min_filter: filter,
                mipmap_filter: wgpu::MipmapFilterMode::Nearest,
                ..Default::default()
            })
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("fn64 frame presentation pipeline layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("fn64 frame presentation pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let texture_extent = texture.size();
        let bind_groups = samplers
            .each_ref()
            .map(|sampler| Self::make_bind_group(device, &bind_group_layout, sampler, texture));
        Self {
            pipeline,
            bind_group_layout,
            samplers,
            bind_groups,
            texture_extent,
            surface_format,
        }
    }

    fn make_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        texture: &wgpu::Texture,
    ) -> wgpu::BindGroup {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64 frame presentation bind group"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
    }

    fn refresh_texture(&mut self, presenter: &Presenter) {
        let texture_extent = presenter.texture().size();
        if texture_extent != self.texture_extent {
            self.bind_groups = self.samplers.each_ref().map(|sampler| {
                Self::make_bind_group(
                    presenter.device(),
                    &self.bind_group_layout,
                    sampler,
                    presenter.texture(),
                )
            });
            self.texture_extent = texture_extent;
        }
    }

    pub fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        viewport: PresentationViewport,
        filter: DisplayFilter,
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fn64 frame presentation pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.pipeline);
        let [sharp, smooth] = &self.bind_groups;
        pass.set_bind_group(
            0,
            match filter {
                DisplayFilter::Sharp => sharp,
                DisplayFilter::Smooth => smooth,
            },
            &[],
        );
        pass.set_viewport(
            viewport.x as f32,
            viewport.y as f32,
            viewport.width as f32,
            viewport.height as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(viewport.x, viewport.y, viewport.width, viewport.height);
        pass.draw(0..3, 0..1);
    }

    pub fn render(
        &mut self,
        presenter: &mut Presenter,
        surface_size: (u32, u32),
        video: &VideoConfig,
    ) -> Result<PresentOutcome, PresentError> {
        self.refresh_texture(presenter);
        let viewport = presentation_viewport(surface_size, video.frame_shape());
        presenter.render_with(|encoder, target, _device, _queue| {
            self.encode(encoder, target, viewport, video.display_filter);
        })
    }

    pub fn prepare(&mut self, presenter: &Presenter) {
        self.refresh_texture(presenter);
    }

    pub fn screenshot(
        &mut self,
        presenter: &Presenter,
        surface_size: (u32, u32),
        video: &VideoConfig,
        staged_rgba: Option<&[u8]>,
    ) -> Result<GameScreenshot, crate::screenshot::CaptureError> {
        use crate::screenshot::CaptureError;
        if surface_size.0 == 0 || surface_size.1 == 0 {
            return Err(CaptureError::NoViewport);
        }
        self.refresh_texture(presenter);
        let source = presenter.texture();
        let (width, height) = (source.width() as usize, source.height() as usize);
        // A skipped surface acquisition can leave a newer VI field in CPU
        // staging. A device-staged field (`None`) is already in the texture.
        if let Some(staged_rgba) = staged_rgba {
            if staged_rgba.len() != width * height * 4 {
                return Err(CaptureError::MalformedFrame {
                    width,
                    height,
                    len: staged_rgba.len(),
                });
            }
            presenter.queue().write_texture(
                source.as_image_copy(),
                staged_rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(source.width() * 4),
                    rows_per_image: Some(source.height()),
                },
                source.size(),
            );
        }
        self.read_game_viewport(presenter.device(), presenter.queue(), surface_size, video)
    }

    fn read_game_viewport(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface_size: (u32, u32),
        video: &VideoConfig,
    ) -> Result<GameScreenshot, crate::screenshot::CaptureError> {
        use crate::screenshot::CaptureError;
        use wgpu::TextureFormat::*;
        let bgra = match self.surface_format {
            Bgra8UnormSrgb | Bgra8Unorm => true,
            Rgba8UnormSrgb | Rgba8Unorm => false,
            other => return Err(CaptureError::UnsupportedFormat(other)),
        };
        let PresentationViewport { width, height, .. } =
            presentation_viewport(surface_size, video.frame_shape());
        let limits = device.limits();
        let row_bytes = u64::from(width) * 4;
        let pitch = row_bytes.next_multiple_of(u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT));
        let buffer_bytes = pitch.checked_mul(u64::from(height));
        if width == 0
            || height == 0
            || width.max(height) > limits.max_texture_dimension_2d
            || pitch > u64::from(u32::MAX)
            || buffer_bytes
                .is_none_or(|size| size > limits.max_buffer_size || size > usize::MAX as u64)
        {
            return Err(CaptureError::Readback(format!(
                "viewport {width}x{height} exceeds device limits"
            )));
        }
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64 game screenshot"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.surface_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64 game screenshot readback"),
            size: pitch * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        self.encode(
            &mut encoder,
            &target.create_view(&Default::default()),
            PresentationViewport {
                x: 0,
                y: 0,
                width,
                height,
            },
            video.display_filter,
        );
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch as u32),
                    rows_per_image: Some(height),
                },
            },
            target.size(),
        );
        let submission = queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        let timeout = std::time::Duration::from_secs(5);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .map_err(|e| CaptureError::Readback(e.to_string()))?;
        rx.recv_timeout(timeout)
            .map_err(|e| CaptureError::Readback(e.to_string()))?
            .map_err(|e| CaptureError::Readback(e.to_string()))?;
        let mapped = buffer
            .slice(..)
            .get_mapped_range()
            .map_err(|e| CaptureError::Readback(e.to_string()))?;
        let mut rgba = Vec::with_capacity(row_bytes as usize * height as usize);
        for row in mapped.chunks_exact(pitch as usize) {
            rgba.extend_from_slice(&row[..row_bytes as usize]);
        }
        if bgra {
            for pixel in rgba.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }
        Ok(GameScreenshot {
            width,
            height,
            rgba,
        })
    }
}

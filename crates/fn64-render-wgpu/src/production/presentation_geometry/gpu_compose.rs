//! Device-resident compose: `presentation_direct_compose.wgsl` or
//! `presentation_detail_compose.wgsl` over a resident geometry raster, into a
//! small pool of output textures that a presenter on the same device samples
//! without a host round trip.

use super::detail::ComposeTables;
use super::PresentationComposeMode;
use crate::device::callback::{poll_until, CallbackError};
use crate::device::pass_timing::{GpuPass, GpuPassClock, GpuSection, TimedEncoder};
use crate::pipeline_timing::PipelineDevice;
use crate::shader_manifest::{
    PRESENTATION_DETAIL_COMPOSE_ENTRY_POINT, PRESENTATION_DETAIL_COMPOSE_WGSL,
    PRESENTATION_DIRECT_COMPOSE_ENTRY_POINT, PRESENTATION_DIRECT_COMPOSE_WGSL,
    PRESENTATION_MOTION_HUD_COPY_ENTRY_POINT, PRESENTATION_MOTION_HUD_COPY_WGSL,
};
use fn64_render::{RenderError, ResidentPresentationImage};
use std::sync::Arc;
use std::time::Duration;

/// Four ready slots, one presenter staging slot and one writer. Saturation
/// refuses the optional generation on both ordinary and motion paths.
pub(super) const POOLED_OUTPUTS: usize = 6;

/// Six 32 MiB RGBA images plus headroom for native input, axes and masks.
/// The separate motion budget still takes precedence on motion requests.
const ORDINARY_COMPOSE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ComposePoolError {
    PoolBusy,
    AuxBudgetExceeded {
        requested: u64,
        live: u64,
        cap: u64,
    },
    AdapterLimitExceeded,
}

/// Logical GPU bytes. Charge the whole retained allocation, including idle
/// capacity, before any queue write or creation for this field.
#[derive(Clone, Copy)]
struct ComposeCapacity {
    live: u64,
    cap: u64,
}

impl ComposeCapacity {
    fn charge(&mut self, requested: u64) -> Result<(), ComposePoolError> {
        self.live = self
            .live
            .checked_add(requested)
            .filter(|&total| total <= self.cap)
            .ok_or(ComposePoolError::AuxBudgetExceeded {
                requested,
                live: self.live,
                cap: self.cap,
            })?;
        Ok(())
    }
}

pub(crate) struct Submission {
    device: wgpu::Device,
    done: std::sync::mpsc::Receiver<()>,
    timeout: Duration,
}

impl Submission {
    pub(crate) fn retire(self) -> Result<(), CallbackError> {
        poll_until(self.done, self.timeout, |mode| self.device.poll(mode))
    }
}

/// Process-unique identity of one live `wgpu::Device` instance.
///
/// `wgpu::Device::PartialEq` only compares `DeviceId` (index + epoch), which
/// collides across distinct `wgpu::Instance`s (`DeviceId(0, 1)` on both).
/// Pairing each device with a process-unique token prevents cross-instance
/// texture sharing from passing a `Device` equality check and panicking inside
/// `wgpu-core`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuDeviceToken(std::num::NonZeroU64);

impl GpuDeviceToken {
    /// Mint a new process-unique token for a newly created `wgpu::Device`.
    pub fn mint() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(std::num::NonZeroU64::new(id).expect("GpuDeviceToken counter overflow"))
    }
}

/// One composed RGBA8 image in device memory.
///
/// The texture is `Rgba8Unorm` holding sRGB-encoded bytes, exactly the CPU
/// compose's bytes. It carries no sRGB view format; a presenter that needs
/// sRGB sampling copies it into its own `Rgba8UnormSrgb` texture, which
/// WebGPU permits between formats that differ only in their sRGB suffix.
#[derive(Debug)]
pub struct GpuComposedImage {
    texture: wgpu::Texture,
    device: wgpu::Device,
    device_token: GpuDeviceToken,
    queue: wgpu::Queue,
    readback_timeout: Duration,
    // Independent of the device so an outstanding callback cannot keep its
    // own device alive on shutdown.
    writes: Arc<()>,
}

impl GpuComposedImage {
    pub(crate) fn from_parts(
        texture: wgpu::Texture,
        device: wgpu::Device,
        device_token: GpuDeviceToken,
        queue: wgpu::Queue,
        readback_timeout: Duration,
    ) -> Self {
        Self {
            texture,
            device,
            device_token,
            queue,
            readback_timeout,
            writes: Arc::default(),
        }
    }

    fn idle(image: &Arc<Self>) -> bool {
        Arc::strong_count(image) == 1 && Arc::strong_count(&image.writes) == 1
    }

    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub const fn device_token(&self) -> GpuDeviceToken {
        self.device_token
    }
}

impl ResidentPresentationImage for GpuComposedImage {
    fn read_rgba8(&self) -> Result<Vec<u8>, RenderError> {
        #[cfg(feature = "field-costs")]
        let _cost =
            fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::Fallback);
        let failed = |reason: String| RenderError::Backend {
            backend: "presentation-geometry-readback",
            reason,
        };
        let (width, height) = (self.texture.width(), self.texture.height());
        let row = width as usize * 4;
        let pitch = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-geometry-readback"),
            size: u64::from(pitch) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-presentation-geometry-readback"),
            });
        encoder.copy_texture_to_buffer(
            self.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(height),
                },
            },
            self.texture.size(),
        );
        self.queue.submit([encoder.finish()]);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.try_send(result);
            });
        #[cfg(feature = "field-costs")]
        let waiting =
            fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::GpuWait);
        poll_until(receiver, self.readback_timeout, |mode| self.device.poll(mode))
            .map_err(|error| failed(error.to_string()))?
            .map_err(|error| failed(error.to_string()))?;
        #[cfg(feature = "field-costs")]
        drop(waiting);
        let mapped = buffer
            .slice(..)
            .get_mapped_range()
            .map_err(|error| failed(error.to_string()))?;
        let mut rgba = Vec::with_capacity(row * height as usize);
        for line in mapped.chunks_exact(pitch as usize) {
            rgba.extend_from_slice(&line[..row]);
        }
        Ok(rgba)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A growable storage buffer rewritten in place each compose.
struct StorageBuffer {
    label: &'static str,
    buffer: Option<wgpu::Buffer>,
}

impl StorageBuffer {
    const fn new(label: &'static str) -> Self {
        Self {
            label,
            buffer: None,
        }
    }

    fn byte_len(&self) -> u64 {
        self.buffer.as_ref().map_or(0, wgpu::Buffer::size)
    }

    fn growth(&self, bytes: usize, limits: &wgpu::Limits) -> Result<u64, ComposePoolError> {
        let size = (bytes as u64)
            .checked_next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
            .filter(|&n| n <= limits.max_buffer_size && n <= limits.max_storage_buffer_binding_size)
            .ok_or(ComposePoolError::AdapterLimitExceeded)?;
        Ok(size.saturating_sub(self.byte_len()))
    }

    fn reserve(&mut self, device: &wgpu::Device, byte_len: usize) -> wgpu::Buffer {
        let size = byte_len as u64;
        match &self.buffer {
            Some(buffer) if buffer.size() >= size => buffer.clone(),
            _ => {
                self.buffer = None;
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(self.label),
                    size: size.next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT),
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.buffer = Some(buffer.clone());
                buffer
            }
        }
    }

    fn write(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, bytes: &[u8]) -> wgpu::Buffer {
        let buffer = self.reserve(device, bytes.len());
        #[cfg(feature = "field-costs")]
        let _upload = fn64_runtime::field_costs::upload(bytes.len());
        queue.write_buffer(&buffer, 0, bytes);
        buffer
    }
}

/// Source of the native post-VI RGBA8 image fed into [`GpuComposer`].
///
/// When VI scanout already produced a [`GpuComposedImage`] on the same device
/// with a 256-byte-aligned row pitch (all standard N64 VI widths: 256, 320,
/// 384, 512, 640), [`Self::ResidentTexture`] copies GPU-to-GPU inside the
/// compose encoder with zero CPU readback and zero `device.poll(Wait)` stalls.
pub(super) enum NativeComposeInput<'a> {
    HostBytes(&'a [u8]),
    ResidentTexture(&'a wgpu::Texture),
}

/// One prepared dispatch; encode it against the geometry raster it was sized for.
pub(crate) struct PreparedCompose {
    bind_inputs: [wgpu::Buffer; 5],
    native_copy: Option<(wgpu::Texture, u32, u32)>,
    mode: PresentationComposeMode,
    /// Invocation grid: one per native pixel or one per output texel.
    dispatch: (u32, u32),
    geometry: (u32, u32),
    /// VI tick of the field, for the geometry trace.
    pub(super) tick: u64,
    pub output: Arc<GpuComposedImage>,
}

pub(crate) struct GpuComposer {
    device: wgpu::Device,
    device_token: GpuDeviceToken,
    queue: wgpu::Queue,
    readback_timeout: Duration,
    native_mean: std::sync::OnceLock<wgpu::ComputePipeline>,
    direct: std::sync::OnceLock<wgpu::ComputePipeline>,
    hud_copy: std::sync::OnceLock<wgpu::ComputePipeline>,
    params: wgpu::Buffer,
    native: StorageBuffer,
    xs: StorageBuffer,
    ys: StorageBuffer,
    overlay_mask: StorageBuffer,
    dummy_overlay_mask: wgpu::Buffer,
    cached_xs: Vec<u32>,
    cached_ys: Vec<u32>,
    upload_scratch: Vec<u8>,
    pool: Vec<Arc<GpuComposedImage>>,
    pass_clock: Option<GpuPassClock>,
}

impl GpuComposer {
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        readback_timeout: Duration,
    ) -> Self {
        Self::new_with_token(device, GpuDeviceToken::mint(), queue, readback_timeout)
    }

    pub(crate) fn new_with_token(
        device: &wgpu::Device,
        device_token: GpuDeviceToken,
        queue: &wgpu::Queue,
        readback_timeout: Duration,
    ) -> Self {
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-detail-compose-params"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let dummy_overlay_mask = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-compose-overlay-mask-dummy"),
            size: 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&dummy_overlay_mask, 0, &[0u8; 4]);
        Self {
            device: device.clone(),
            device_token,
            queue: queue.clone(),
            readback_timeout,
            native_mean: std::sync::OnceLock::new(),
            direct: std::sync::OnceLock::new(),
            hud_copy: std::sync::OnceLock::new(),
            params,
            native: StorageBuffer::new("fn64-presentation-detail-compose-native"),
            xs: StorageBuffer::new("fn64-presentation-detail-compose-axis-x"),
            ys: StorageBuffer::new("fn64-presentation-detail-compose-axis-y"),
            overlay_mask: StorageBuffer::new("fn64-presentation-compose-overlay-mask"),
            dummy_overlay_mask,
            cached_xs: Vec::new(),
            cached_ys: Vec::new(),
            upload_scratch: Vec::new(),
            pool: Vec::new(),
            pass_clock: GpuPassClock::from_trace(device, queue),
        }
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn set_pass_clock(&mut self, clock: Option<GpuPassClock>) {
        self.pass_clock = clock;
    }

    /// Current bytes held by pooled compose output textures and auxiliary
    /// compose buffers (used by `SharedVramBudget`'s 64 MiB aux cap).
    pub(super) fn aux_resident_bytes(&self) -> u64 {
        let pool_bytes: u64 = self
            .pool
            .iter()
            .map(|img| {
                u64::from(img.texture.width())
                    .saturating_mul(u64::from(img.texture.height()))
                    .saturating_mul(4)
            })
            .fold(0u64, u64::saturating_add);
        pool_bytes
            .saturating_add(self.params.size())
            .saturating_add(self.native.byte_len())
            .saturating_add(self.xs.byte_len())
            .saturating_add(self.ys.byte_len())
            .saturating_add(self.overlay_mask.byte_len())
            .saturating_add(self.dummy_overlay_mask.size())
    }

    /// Strict bounded-pool output acquisition for 120 Hz motion replay:
    /// NEVER allocates unpooled overflow when all `POOLED_OUTPUTS` (6) slots
    /// are busy, and checks `aux_budget_cap` + adapter limits BEFORE allocating.
    pub(super) fn try_acquire_pooled(
        &mut self,
        width: u32,
        height: u32,
        external_aux_bytes: u64,
        aux_budget_cap: u64,
    ) -> Result<Arc<GpuComposedImage>, ComposePoolError> {
        self.acquire_output(
            width,
            height,
            ComposeCapacity {
                live: external_aux_bytes,
                cap: aux_budget_cap,
            },
        )
    }

    fn acquire_output(
        &mut self,
        width: u32,
        height: u32,
        mut capacity: ComposeCapacity,
    ) -> Result<Arc<GpuComposedImage>, ComposePoolError> {
        let limit = self.device.limits().max_texture_dimension_2d;
        if width == 0 || height == 0 || width > limit || height > limit {
            return Err(ComposePoolError::AdapterLimitExceeded);
        }
        self.retain_outputs(width, height);
        capacity.charge(self.aux_resident_bytes())?;
        if let Some(idle) = self.idle_output(width, height) {
            return Ok(idle);
        }
        if self.pool.len() >= POOLED_OUTPUTS {
            return Err(ComposePoolError::PoolBusy);
        }
        capacity.charge(u64::from(width) * u64::from(height) * 4)?;
        let image = self.create_output(width, height);
        self.pool.push(Arc::clone(&image));
        Ok(image)
    }

    /// Admit all retained resources and pending growth before submitting uploads.
    /// Motion replay includes external scratch usage in its tighter budget.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_visible_pooled(
        &mut self,
        native_input: NativeComposeInput<'_>,
        tables: &ComposeTables,
        scale: u32,
        visible: std::ops::Range<u32>,
        cpu_overlay_mask: Option<&[u32]>,
        color_32bit: bool,
        external_aux_bytes: u64,
        aux_budget_cap: u64,
    ) -> Result<PreparedCompose, ComposePoolError> {
        let out_w = tables
            .output_width
            .checked_mul(scale)
            .ok_or(ComposePoolError::AdapterLimitExceeded)?;
        let out_h = tables
            .native_height
            .checked_mul(scale)
            .ok_or(ComposePoolError::AdapterLimitExceeded)?;
        let native_bytes = (tables.native_width as usize)
            .checked_mul(tables.native_height as usize)
            .and_then(|p| p.checked_mul(4))
            .ok_or(ComposePoolError::AdapterLimitExceeded)?;
        let limits = self.device.limits();
        let mut capacity = ComposeCapacity {
            live: external_aux_bytes,
            cap: aux_budget_cap,
        };
        capacity.charge(self.native.growth(native_bytes, &limits)?)?;
        capacity.charge(
            self.xs
                .growth(std::mem::size_of_val(tables.xs.as_slice()), &limits)?,
        )?;
        capacity.charge(
            self.ys
                .growth(std::mem::size_of_val(tables.ys.as_slice()), &limits)?,
        )?;
        if let Some(mask) = cpu_overlay_mask {
            capacity.charge(
                self.overlay_mask
                    .growth(std::mem::size_of_val(mask), &limits)?,
            )?;
        }
        let output = self.acquire_output(out_w, out_h, capacity)?;
        Ok(self.upload(
            native_input,
            tables,
            scale,
            visible,
            cpu_overlay_mask,
            color_32bit,
            output,
        ))
    }

    fn build_compute_pipeline(
        device: &wgpu::Device,
        label: &'static str,
        source: &'static str,
        entry_point: &'static str,
    ) -> wgpu::ComputePipeline {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        device.recorded_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: None,
            module: &module,
            entry_point: Some(entry_point),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        })
    }

    fn native_mean_pipeline(&self) -> &wgpu::ComputePipeline {
        self.native_mean.get_or_init(|| {
            Self::build_compute_pipeline(
                &self.device,
                "fn64-presentation-detail-compose",
                PRESENTATION_DETAIL_COMPOSE_WGSL,
                PRESENTATION_DETAIL_COMPOSE_ENTRY_POINT,
            )
        })
    }

    fn direct_pipeline(&self) -> &wgpu::ComputePipeline {
        self.direct.get_or_init(|| {
            Self::build_compute_pipeline(
                &self.device,
                "fn64-presentation-direct-compose",
                PRESENTATION_DIRECT_COMPOSE_WGSL,
                PRESENTATION_DIRECT_COMPOSE_ENTRY_POINT,
            )
        })
    }

    fn hud_copy_pipeline(&self) -> &wgpu::ComputePipeline {
        self.hud_copy.get_or_init(|| {
            Self::build_compute_pipeline(
                &self.device,
                "fn64-presentation-motion-hud-copy",
                PRESENTATION_MOTION_HUD_COPY_WGSL,
                PRESENTATION_MOTION_HUD_COPY_ENTRY_POINT,
            )
        })
    }

    /// Encode exact bit-for-bit current-endpoint RGBA8 copy under the
    /// geometry-resolution current opaque HUD coverage mask (`hud_mask_geom`),
    /// evaluated at exact output-resolution Direct resampling taps. Runs after
    /// Direct compose and before shared post-processing.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn encode_protected_hud_copy(
        &self,
        encoder: &mut TimedEncoder,
        prepared: &PreparedCompose,
        hud_mask_geom: &wgpu::Texture,
        curr_endpoint: &wgpu::Texture,
        scene_3d: &wgpu::Texture,
        output: &GpuComposedImage,
    ) -> Submission {
        let [params, _, xs, ys, _] = &prepared.bind_inputs;
        let mask_view = hud_mask_geom.create_view(&wgpu::TextureViewDescriptor::default());
        let curr_view = curr_endpoint.create_view(&wgpu::TextureViewDescriptor::default());
        let scene_view = scene_3d.create_view(&wgpu::TextureViewDescriptor::default());
        let out_view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-presentation-motion-hud-copy"),
            layout: &self.hud_copy_pipeline().get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: xs.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: ys.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&mask_view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&curr_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&scene_view),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::TextureView(&out_view),
                },
            ],
        });
        let samples = encoder.timer.pass(GpuPass::HudCopy);
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("fn64-presentation-motion-hud-copy"),
            timestamp_writes: samples.compute(),
        });
        pass.set_pipeline(self.hud_copy_pipeline());
        pass.set_bind_group(0, &bind_group, &[]);
        pass.dispatch_workgroups(
            output.texture.width().div_ceil(8),
            output.texture.height().div_ceil(8),
            1,
        );
        drop(pass);
        self.fence(encoder, output)
    }

    fn retain_outputs(&mut self, width: u32, height: u32) {
        self.pool.retain(|image| {
            !GpuComposedImage::idle(image)
                || (image.texture.width(), image.texture.height()) == (width, height)
        });
    }

    fn idle_output(&self, width: u32, height: u32) -> Option<Arc<GpuComposedImage>> {
        // A reader can release an old-size image between retain and lookup.
        self.pool.iter().find(|image| {
            GpuComposedImage::idle(image)
                && (image.texture.width(), image.texture.height()) == (width, height)
        }).cloned()
    }

    fn create_output(&self, width: u32, height: u32) -> Arc<GpuComposedImage> {
        Arc::new(GpuComposedImage {
            texture: self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("fn64-presentation-detail-composed"),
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
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            }),
            device: self.device.clone(),
            device_token: self.device_token,
            queue: self.queue.clone(),
            readback_timeout: self.readback_timeout,
            writes: Arc::default(),
        })
    }

    /// Incompatible resident scanout is a temporary HD-only gap. Calling
    /// `rgba8` on it would synchronously read the native image back to the host.
    pub(super) fn native_input<'a>(
        &self,
        native: &'a fn64_render::PresentedPostViField,
        tables: &ComposeTables,
    ) -> Option<NativeComposeInput<'a>> {
        let Some(resident) = native.resident_image() else {
            return Some(NativeComposeInput::HostBytes(native.rgba8()));
        };
        let image = resident.as_any().downcast_ref::<GpuComposedImage>()?;
        let texture = image.texture();
        (image.device_token() == self.device_token
            && image.device() == &self.device
            && texture.usage().contains(wgpu::TextureUsages::COPY_SRC)
            && (tables.native_width * 4).is_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            && (texture.width(), texture.height()) == (tables.native_width, tables.native_height))
            .then_some(NativeComposeInput::ResidentTexture(texture))
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn prepare(
        &mut self,
        native_rgba8: &[u8],
        tables: &ComposeTables,
        scale: u32,
    ) -> PreparedCompose {
        self.prepare_visible(
            NativeComposeInput::HostBytes(native_rgba8),
            tables,
            scale,
            0..tables.native_width,
            None,
            false,
        )
        .expect("test field fits the ordinary compose pool")
    }

    /// Upload the native field (or schedule a zero-readback GPU-to-GPU copy
    /// from a same-device resident VI texture) and axis tables and choose an
    /// output image. Native columns outside `visible` compose to black. When
    /// `cpu_overlay_mask` is `Some`, set bits select live native VI pixels
    /// instead of upscaled geometry so partial CPU RDRAM updates stay exact.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_visible(
        &mut self,
        native_input: NativeComposeInput<'_>,
        tables: &ComposeTables,
        scale: u32,
        visible: std::ops::Range<u32>,
        cpu_overlay_mask: Option<&[u32]>,
        color_32bit: bool,
    ) -> Result<PreparedCompose, ComposePoolError> {
        self.prepare_visible_pooled(
            native_input,
            tables,
            scale,
            visible,
            cpu_overlay_mask,
            color_32bit,
            0,
            ORDINARY_COMPOSE_BYTES,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn upload(
        &mut self,
        native_input: NativeComposeInput<'_>,
        tables: &ComposeTables,
        scale: u32,
        visible: std::ops::Range<u32>,
        cpu_overlay_mask: Option<&[u32]>,
        color_32bit: bool,
        output: Arc<GpuComposedImage>,
    ) -> PreparedCompose {
        let native_bytes = tables.native_width as usize * tables.native_height as usize * 4;
        let words = match tables.mode {
            PresentationComposeMode::NativeMean => 1,
            PresentationComposeMode::Direct => 2,
        };
        assert_eq!(
            tables.xs.len(),
            (tables.output_width * scale * words) as usize
        );
        assert_eq!(
            tables.ys.len(),
            (tables.native_height * scale * words) as usize
        );
        let has_overlay = cpu_overlay_mask.is_some();
        // Columns are at most 1023: bit 0 gamma, bits 1..12 / 12..23 visible
        // columns, bit 23 partial CPU overlay mask active, bit 24 32-bit color
        // precision compose mode.
        let flags = u32::from(tables.gamma)
            | visible.start << 1
            | visible.end << 12
            | u32::from(has_overlay) << 23
            | u32::from(color_32bit) << 24;
        let mut params = [0u8; 32];
        params[0..4].copy_from_slice(&tables.output_width.to_le_bytes());
        params[4..8].copy_from_slice(&tables.native_height.to_le_bytes());
        params[8..12].copy_from_slice(&scale.to_le_bytes());
        params[12..16].copy_from_slice(&flags.to_le_bytes());
        params[16..20].copy_from_slice(&tables.native_width.to_le_bytes());
        params[20..24].copy_from_slice(&tables.native_pad.to_le_bytes());
        #[cfg(feature = "field-costs")]
        let _upload = fn64_runtime::field_costs::upload(params.len());
        self.queue.write_buffer(&self.params, 0, &params);
        #[cfg(feature = "field-costs")]
        drop(_upload);
        let (native, native_copy) = match native_input {
            NativeComposeInput::HostBytes(native_rgba8) => {
                assert_eq!(
                    native_rgba8.len(),
                    native_bytes,
                    "native field bytes must match its extent"
                );
                (
                    self.native.write(&self.device, &self.queue, native_rgba8),
                    None,
                )
            }
            NativeComposeInput::ResidentTexture(texture) => {
                assert_eq!(
                    (texture.width(), texture.height()),
                    (tables.native_width, tables.native_height),
                    "resident native texture extent must match tables"
                );
                assert!(
                    (tables.native_width * 4).is_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
                    "resident native GPU copy requires 256-byte-aligned row pitch"
                );
                (
                    self.native.reserve(&self.device, native_bytes),
                    Some((texture.clone(), tables.native_width, tables.native_height)),
                )
            }
        };
        let xs = if self.xs.buffer.is_some() && self.cached_xs == tables.xs {
            self.xs.buffer.as_ref().unwrap().clone()
        } else {
            self.upload_scratch.clear();
            self.upload_scratch.reserve(tables.xs.len() * 4);
            for value in &tables.xs {
                self.upload_scratch.extend_from_slice(&value.to_le_bytes());
            }
            self.cached_xs.clear();
            self.cached_xs.extend_from_slice(&tables.xs);
            self.xs
                .write(&self.device, &self.queue, &self.upload_scratch)
        };
        let ys = if self.ys.buffer.is_some() && self.cached_ys == tables.ys {
            self.ys.buffer.as_ref().unwrap().clone()
        } else {
            self.upload_scratch.clear();
            self.upload_scratch.reserve(tables.ys.len() * 4);
            for value in &tables.ys {
                self.upload_scratch.extend_from_slice(&value.to_le_bytes());
            }
            self.cached_ys.clear();
            self.cached_ys.extend_from_slice(&tables.ys);
            self.ys
                .write(&self.device, &self.queue, &self.upload_scratch)
        };
        let overlay_mask = match cpu_overlay_mask {
            Some(mask) => {
                self.upload_scratch.clear();
                self.upload_scratch.reserve(mask.len() * 4);
                for value in mask {
                    self.upload_scratch.extend_from_slice(&value.to_le_bytes());
                }
                self.overlay_mask
                    .write(&self.device, &self.queue, &self.upload_scratch)
            }
            None => self.dummy_overlay_mask.clone(),
        };
        let dispatch = match tables.mode {
            PresentationComposeMode::NativeMean => (tables.native_width, tables.native_height),
            PresentationComposeMode::Direct => {
                (tables.output_width * scale, tables.native_height * scale)
            }
        };
        PreparedCompose {
            bind_inputs: [self.params.clone(), native, xs, ys, overlay_mask],
            native_copy,
            mode: tables.mode,
            dispatch,
            geometry: (tables.geometry_width, tables.geometry_height),
            tick: super::trace::NONE,
            output,
        }
    }

    /// # Panics
    /// If `geometry` is not the raster extent `prepare` was given.
    pub(crate) fn encode(
        &self,
        encoder: &mut TimedEncoder,
        geometry: &wgpu::Texture,
        prepared: &PreparedCompose,
    ) -> Submission {
        assert_eq!(
            (geometry.width(), geometry.height()),
            prepared.geometry,
            "compose geometry raster extent"
        );
        let [params, native, xs, ys, overlay_mask] = &prepared.bind_inputs;
        if let Some((source_texture, width, height)) = &prepared.native_copy {
            encoder.copy_texture_to_buffer(
                source_texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: native,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width * 4),
                        rows_per_image: Some(*height),
                    },
                },
                wgpu::Extent3d {
                    width: *width,
                    height: *height,
                    depth_or_array_layers: 1,
                },
            );
        }
        let pipeline = match prepared.mode {
            PresentationComposeMode::NativeMean => self.native_mean_pipeline(),
            PresentationComposeMode::Direct => self.direct_pipeline(),
        };
        let geometry_view = geometry.create_view(&wgpu::TextureViewDescriptor::default());
        let output_view = prepared
            .output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-presentation-detail-compose"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: native.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: xs.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: ys.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&geometry_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&output_view),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: overlay_mask.as_entire_binding(),
                },
            ],
        });
        encoder.timer.set_tick(prepared.tick);
        let samples = encoder.timer.pass(GpuPass::Compose);
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("fn64-presentation-detail-compose"),
            timestamp_writes: samples.compute(),
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.dispatch_workgroups(
            prepared.dispatch.0.div_ceil(8),
            prepared.dispatch.1.div_ceil(8),
            1,
        );
        drop(pass);
        self.fence(encoder, &prepared.output)
    }

    fn fence(&self, encoder: &mut wgpu::CommandEncoder, output: &GpuComposedImage) -> Submission {
        // The window can discard a superseded field before the queue finishes
        // writing it. Hold the slot through the callback, even if the receiver
        // is dropped, and release it before waking the next worker job.
        let writes = Arc::clone(&output.writes);
        let (sender, done) = std::sync::mpsc::sync_channel(1);
        encoder.on_submitted_work_done(move || {
            drop(writes);
            let _ = sender.try_send(());
        });
        Submission {
            device: self.device.clone(),
            done,
            timeout: self.readback_timeout,
        }
    }

    /// Compose against an already resident raster in its own submission.
    pub(super) fn submit(
        &self,
        geometry: &wgpu::Texture,
        prepared: &PreparedCompose,
    ) -> Submission {
        let encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-presentation-detail-compose"),
            });
        let mut encoder =
            TimedEncoder::new(encoder, self.pass_clock.as_ref(), GpuSection::Compose);
        let submission = self.encode(&mut encoder, geometry, prepared);
        self.queue.submit([encoder.finish()]);
        submission
    }
}

#[cfg(all(test, feature = "host-gpu-tests"))]
mod tests {
    use super::super::{
        detail, worker, PresentationFallbackDiagnostic, PresentationGeometryControl,
        PresentationGeometryScale, PublishedGeometry, Refusal,
    };
    use super::*;
    use crate::{ColorTargetExtent, ColorTargetFormat, ColorTargetKey};
    use fn64_render::{PresentedPostViField, ViPresentation, ViScanoutRegisters, ViScanoutState};

    mod pass_timing;

    const KEY_ADDRESS: u32 = 0x2000;

    struct Scene {
        name: &'static str,
        /// Native extent, then guest target extent.
        native: (u32, u32),
        target: (u32, u32),
        /// First guest row the VI origin names.
        origin_row: u32,
        x_scale: u32,
        y_scale: u32,
        native_rgba8: Vec<u8>,
        geometry: Box<dyn Fn(u32) -> Vec<u8>>,
    }

    fn field(scene: &Scene) -> (PresentedPostViField, ColorTargetKey) {
        let (width, height) = scene.native;
        let (target_width, target_height) = scene.target;
        let mut words = [0; 14];
        words[0] = 0x13202;
        words[1] = KEY_ADDRESS + scene.origin_row * target_width * 2;
        words[2] = target_width;
        words[9] = (12 << 16) | (12 + width);
        words[10] = (20 << 16) | (20 + 2 * height);
        words[12] = scene.x_scale;
        words[13] = scene.y_scale;
        let presentation = ViPresentation {
            blanked: false,
            fade: None,
            repeat_line: false,
            noise_seed: 0,
            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
        };
        let field =
            PresentedPostViField::rgba8888(presentation, width, height, scene.native_rgba8.clone())
                .unwrap();
        let key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalAddress::try_new(KEY_ADDRESS).unwrap(),
            ColorTargetExtent::try_new(target_width, target_height).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        (field, key)
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 32) as u32
        }
        fn byte(&mut self) -> u8 {
            self.next() as u8
        }
    }

    fn opaque(rgb: [u8; 3], alpha: u8) -> [u8; 4] {
        [rgb[0], rgb[1], rgb[2], alpha]
    }

    fn image(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .flat_map(|(x, y)| pixel(x, y))
            .collect()
    }

    const LIT: [u8; 3] = [225, 194, 161];
    const DARK: [u8; 3] = [24, 32, 41];
    const SOFT: [u8; 3] = [124, 113, 101];
    const MATERIALS: [[u8; 3]; 5] = [LIT, DARK, SOFT, [200, 40, 60], [30, 180, 90]];

    fn scenes() -> Vec<Scene> {
        let diagonal = |w: u32, h: u32| {
            image(w, h, move |x, y| {
                opaque(if x >= y { LIT } else { DARK }, 255)
            })
        };
        let sharp = |w: u32, h: u32| {
            Box::new(move |s: u32| {
                image(w * s, h * s, move |x, y| {
                    opaque(if x >= y { LIT } else { DARK }, 0)
                })
            }) as Box<dyn Fn(u32) -> Vec<u8>>
        };
        let mut softened = diagonal(19, 13);
        for i in 0..13 {
            let at = 4 * (i * 19 + i) as usize;
            softened[at..at + 3].copy_from_slice(&SOFT);
        }
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let noise: Vec<u8> = (0..23 * 17 * 4).map(|_| rng.byte()).collect();
        let blocks: Vec<u8> = image(21, 15, |x, y| {
            let material = MATERIALS[((x / 3 + y / 2 * 5) as usize * 7 + (x * y) as usize) % 5];
            opaque(material, (x * 11 + y) as u8)
        });
        vec![
            Scene {
                name: "flat",
                native: (17, 11),
                target: (17, 11),
                origin_row: 0,
                x_scale: 1024,
                y_scale: 1024,
                native_rgba8: image(17, 11, |_, _| [90, 140, 200, 77]),
                geometry: Box::new(|s| {
                    let mut rng = Rng(7);
                    (0..17 * 11 * s * s * 4).map(|_| rng.byte()).collect()
                }),
            },
            Scene {
                name: "high-contrast edge",
                native: (19, 13),
                target: (19, 13),
                origin_row: 0,
                x_scale: 1024,
                y_scale: 1024,
                native_rgba8: diagonal(19, 13),
                geometry: sharp(19, 13),
            },
            Scene {
                name: "silhouette mix",
                native: (19, 13),
                target: (19, 13),
                origin_row: 0,
                x_scale: 1024,
                y_scale: 1024,
                native_rgba8: softened,
                geometry: sharp(19, 13),
            },
            Scene {
                name: "clamped border, origin offset and VI resample phase",
                native: (12, 9),
                target: (18, 14),
                origin_row: 3,
                // Step 1.5 with no offset clamps the first 4x samples at zero.
                x_scale: 0x600,
                y_scale: 0x0180_04c0,
                native_rgba8: image(12, 9, |x, y| {
                    opaque(if (x + 2 * y) % 5 < 2 { LIT } else { DARK }, 200)
                }),
                geometry: Box::new(|s| {
                    image(18 * s, 14 * s, move |x, y| {
                        opaque(
                            if (x + 2 * y) % (5 * s) < 2 * s {
                                LIT
                            } else {
                                DARK
                            },
                            9,
                        )
                    })
                }),
            },
            Scene {
                name: "gradient",
                native: (23, 17),
                target: (23, 17),
                origin_row: 0,
                x_scale: 1024,
                y_scale: 1024,
                native_rgba8: image(23, 17, |x, y| [(x * 11) as u8, (y * 15) as u8, 128, 255]),
                geometry: Box::new(|s| {
                    image(23 * s, 17 * s, move |x, y| {
                        [
                            (x * 11 / s) as u8 ^ 3,
                            (y * 15 / s) as u8,
                            255 - (x + y) as u8,
                            0,
                        ]
                    })
                }),
            },
            Scene {
                name: "noise",
                native: (23, 17),
                target: (23, 17),
                origin_row: 0,
                x_scale: 1024,
                y_scale: 1024,
                native_rgba8: noise,
                geometry: Box::new(|s| {
                    let mut rng = Rng(0xdead_beef_cafe);
                    (0..23 * 17 * s * s * 4).map(|_| rng.byte()).collect()
                }),
            },
            Scene {
                name: "jittered material blocks",
                native: (21, 15),
                target: (21, 16),
                origin_row: 1,
                x_scale: 1024,
                y_scale: 1024,
                native_rgba8: blocks,
                geometry: Box::new(|s| {
                    image(21 * s, 16 * s, move |x, y| {
                        let (nx, ny) = (x / s, (y / s).saturating_sub(1));
                        let base = MATERIALS
                            [((nx / 3 + ny / 2 * 5) as usize * 7 + (nx * ny) as usize) % 5];
                        let jitter =
                            (Rng(u64::from(x * 977 + y * 131 + 1)).next() % 41) as i32 - 20;
                        let c = |v: u8| (i32::from(v) + jitter).clamp(0, 255) as u8;
                        [c(base[0]), c(base[1]), c(base[2]), 0]
                    })
                }),
            },
        ]
        .into_iter()
        .chain([msaa_edges(false), msaa_edges(true)])
        .chain((0..4).map(|seed| {
            let mut rng = Rng(0x5eed_0000 + seed);
            let palette = (0..6)
                .map(|_| [0; 3].map(|_| LEVELS[rng.next() as usize % LEVELS.len()]))
                .collect();
            lattice(seed, palette)
        }))
        // Two materials whose contrast sits at MIN_EDGE_CONTRAST - 1, at it and
        // beyond it, with equal spreads on two or three channels.
        .chain(
            [
                [33, 33, 0],
                [32, 32, 5],
                [34, 34, 34],
                [33, 0, 33],
                [0, 33, 33],
                [33, 33, 33],
                [32, 31, 32],
            ]
            .into_iter()
            .enumerate()
            .map(|(seed, delta)| {
                let base = [60u8, 70, 80];
                let other = [0, 1, 2].map(|c| base[c] + delta[c]);
                lattice(100 + seed as u64, vec![base, other])
            }),
        )
        .collect()
    }

    /// A multisample resolve: every geometry pixel blends two or three
    /// materials by a coverage fraction in 1/4 steps, the native field is the
    /// majority material, and `softened` adds VI blends along the edges.
    fn msaa_edges(softened: bool) -> Scene {
        let (width, height) = (27, 19);
        let material = |x: u32, y: u32| {
            let m = if 2 * x + 3 >= 3 * y { 0 } else { 1 };
            if x + y > 30 {
                m + 2
            } else {
                m
            }
        };
        let mix = |colors: &[([u8; 3], u32)]| {
            let total: u32 = colors.iter().map(|&(_, w)| w).sum();
            let c = |i: usize| {
                let sum: u32 = colors.iter().map(|&(rgb, w)| u32::from(rgb[i]) * w).sum();
                ((sum + total / 2) / total) as u8
            };
            [c(0), c(1), c(2)]
        };
        let native = image(width, height, |x, y| {
            let here = MATERIALS[material(x, y)];
            let rgb = if softened && material(x + 1, y) != material(x, y) {
                mix(&[(here, 1), (MATERIALS[material(x + 1, y)], 1)])
            } else {
                here
            };
            opaque(rgb, (3 * x + y) as u8)
        });
        Scene {
            name: if softened {
                "softened msaa edges"
            } else {
                "msaa edges"
            },
            native: (width, height),
            target: (width, height),
            origin_row: 0,
            x_scale: 1024,
            y_scale: 1024,
            native_rgba8: native,
            geometry: Box::new(move |s| {
                image(width * s, height * s, move |x, y| {
                    let mut weights = [0u32; 5];
                    for (ox, oy) in [(1, 3), (3, 1), (5, 7), (7, 5)] {
                        let fx = 8 * x + ox;
                        let fy = 8 * y + oy;
                        let m = if 2 * fx + 3 * 8 * s >= 3 * fy { 0 } else { 1 };
                        let m = if fx + fy > 30 * 8 * s { m + 2 } else { m };
                        weights[m] += 1;
                    }
                    let colors: Vec<_> = (0..5)
                        .filter(|&m| weights[m] != 0)
                        .map(|m| (MATERIALS[m], weights[m]))
                        .collect();
                    opaque(mix(&colors), 0)
                })
            }),
        }
    }

    const LEVELS: [u8; 8] = [0, 17, 33, 34, 50, 66, 67, 100];

    /// Channels and geometry offsets sit on and beside every compose threshold
    /// (16, 32, 33), so ties and boundary comparisons occur on many pixels.
    fn lattice(seed: u64, palette: Vec<[u8; 3]>) -> Scene {
        const OFFSETS: [i32; 11] = [-33, -32, -17, -16, -15, 0, 15, 16, 17, 32, 33];
        let (width, height) = (40, 30);
        let mut rng = Rng(0x1a77_1ce0 + seed);
        let materials: Vec<usize> = (0..width * height)
            .map(|_| rng.next() as usize % palette.len())
            .collect();
        let native = image(width, height, |x, y| {
            opaque(palette[materials[(y * width + x) as usize]], (x ^ y) as u8)
        });
        Scene {
            name: "threshold lattice",
            native: (width, height),
            target: (width, height),
            origin_row: 0,
            x_scale: 1024,
            y_scale: 1024,
            native_rgba8: native,
            geometry: Box::new(move |s| {
                let mut rng = Rng(0xfeed_0000 + seed * 4 + u64::from(s));
                (0..width * height * s * s)
                    .flat_map(|_| {
                        let base = palette[rng.next() as usize % palette.len()];
                        let mut offset = || {
                            if rng.next() % 3 == 0 {
                                0
                            } else {
                                OFFSETS[rng.next() as usize % OFFSETS.len()]
                            }
                        };
                        let channel = |v: u8, o: i32| (i32::from(v) + o).clamp(0, 255) as u8;
                        let rgb = [
                            channel(base[0], offset()),
                            channel(base[1], offset()),
                            channel(base[2], offset()),
                        ];
                        opaque(rgb, 0)
                    })
                    .collect::<Vec<_>>()
            }),
        }
    }

    fn device() -> (wgpu::Device, wgpu::Queue, Duration) {
        let request = crate::UninitializedTrianglePipeline::new(crate::HeadlessBackend::AnyNative);
        let crate::TrianglePipelineDeviceOutcome::Ready(pipeline) =
            pollster::block_on(request.request()).unwrap()
        else {
            panic!("host GPU required")
        };
        (
            pipeline.device().clone(),
            pipeline.queue().clone(),
            pipeline.poll_timeout(),
        )
    }

    fn geometry_texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        rgba8: &[u8],
    ) -> wgpu::Texture {
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            texture.as_image_copy(),
            rgba8,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            size,
        );
        texture
    }

    /// The shell presenter stages a composed image by copying its visible
    /// columns into an `Rgba8UnormSrgb` texture; the copy must be raw bytes.
    #[test]
    fn required_host_composed_image_copies_into_srgb_staging_byte_for_byte() {
        let (device, queue, poll_timeout) = device();
        let mut composer = GpuComposer::new(&device, &queue, poll_timeout);
        let scene = scenes().into_iter().find(|s| s.name == "gradient").unwrap();
        let (field, key) = field(&scene);
        let scale = 4;
        let geometry = (scene.geometry)(scale);
        let tables =
            detail::tables(&field, key, scale, PresentationComposeMode::NativeMean).unwrap();
        let raster = geometry_texture(
            &device,
            &queue,
            tables.geometry_width,
            tables.geometry_height,
            &geometry,
        );
        let prepared = composer.prepare(field.rgba8(), &tables, scale);
        composer.submit(&raster, &prepared).retire().unwrap();
        let full = prepared.output.read_rgba8().unwrap();
        let (width, height) = (
            prepared.output.texture().width() - scale,
            prepared.output.texture().height(),
        );
        let staging = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_texture(
            prepared.output.texture().as_image_copy(),
            staging.as_image_copy(),
            staging.size(),
        );
        queue.submit([encoder.finish()]);
        let staged = GpuComposedImage {
            texture: staging,
            device: device.clone(),
            device_token: GpuDeviceToken::mint(),
            queue: queue.clone(),
            readback_timeout: poll_timeout,
            writes: Arc::default(),
        }
        .read_rgba8()
        .unwrap();
        let stride = prepared.output.texture().width() as usize * 4;
        let cropped: Vec<u8> = full
            .chunks_exact(stride)
            .flat_map(|row| &row[..width as usize * 4])
            .copied()
            .collect();
        assert_eq!(staged, cropped);
    }

    fn ordinary_job(
        control: &PresentationGeometryControl,
        native: &PresentedPostViField,
        key: ColorTargetKey,
        generation: u64,
    ) -> worker::Job {
        worker::Job {
            epoch: control.0.epoch(),
            native: native.share_native_field(),
            geometry: PublishedGeometry {
                key,
                generation,
                endpoint_key: worker::MotionEndpointKey::Bank(generation),
                scale: PresentationGeometryScale::X4,
                mode: PresentationComposeMode::Direct,
                seed: Arc::new(super::super::uniform_seed_bytes_for_rgba(
                    key,
                    [255, 0, 0, 255],
                )),
                cleared_by_rdp: true,
                lineage: Default::default(),
                draws: Default::default(),
                widescreen: None,
            },
            cpu_overlay_dirty: None,
        }
    }

    #[test]
    fn ordinary_compose_refuses_a_seventh_reader_and_recovers_on_release() {
        let control = PresentationGeometryControl::default();
        control.set_scale(Some(PresentationGeometryScale::X4));
        let (native, key) = field(&scenes()[0]);
        let mut render = super::super::worker_renderer(Arc::clone(&control.0));
        let mut run = |generation| {
            let job = ordinary_job(&control, &native, key, generation);
            let (output, submission) = render(worker::WorkerTask::Ordinary(job));
            let worker::WorkerOutput::Ordinary(field) = output else {
                panic!("expected ordinary output")
            };
            assert_eq!(submission.is_some(), field.presentation_geometry().is_ok());
            if let Some(fence) = submission {
                fence.retire().unwrap();
            }
            field
        };
        let mut held: Vec<_> = (1..=POOLED_OUTPUTS as u64).map(&mut run).collect();
        assert!(held.iter().all(|f| f.presentation_geometry().is_ok()));
        let refused = run(7);
        assert!(refused.same_native_field(&native));
        assert_eq!(
            refused.presentation_geometry().unwrap_err(),
            Refusal::Superseded
        );
        assert_eq!(
            control.last_fallback_diagnostic(),
            Some(PresentationFallbackDiagnostic::WorkerSuperseded)
        );
        held.pop();
        assert_eq!(run(8).presentation_geometry().unwrap().scale(), 4);
    }

    #[test]
    fn ordinary_compose_refuses_incompatible_resident_without_readback() {
        #[derive(Debug)]
        struct ForeignImage;
        impl ResidentPresentationImage for ForeignImage {
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            fn read_rgba8(&self) -> Result<Vec<u8>, RenderError> {
                panic!("ordinary compose attempted a host readback")
            }
        }

        let control = PresentationGeometryControl::default();
        control.set_scale(Some(PresentationGeometryScale::X4));
        let (native, key) = field(&scenes()[0]);
        let resident = PresentedPostViField::resident(
            native.presentation(),
            native.width(),
            native.height(),
            Arc::new(ForeignImage),
        )
        .unwrap();
        let job = ordinary_job(&control, &resident, key, 1);
        let mut render = super::super::worker_renderer(Arc::clone(&control.0));
        let (output, submission) = render(worker::WorkerTask::Ordinary(job));
        let worker::WorkerOutput::Ordinary(field) = output else {
            panic!("expected ordinary output")
        };
        assert!(submission.is_none());
        assert!(field.same_native_field(&resident));
        assert_eq!(
            field.presentation_geometry().unwrap_err(),
            Refusal::UnsupportedScanout
        );
        assert_eq!(
            control.last_fallback_diagnostic(),
            Some(PresentationFallbackDiagnostic::ScanoutUnsupportedScaleOrMode)
        );
    }

    #[test]
    fn presentation_worker_stall_65ms_coalesces_pending_generations() {
        use std::sync::mpsc;
        use std::time::Instant;

        let control = PresentationGeometryControl::default();
        control.set_scale(Some(PresentationGeometryScale::X4));
        let shared = &control.0;
        let (native, key) = field(&scenes()[0]);
        let submit = |generation| {
            let mut presentation = native.presentation();
            presentation.noise_seed = generation;
            let mut field = PresentedPostViField::rgba8888(
                presentation,
                native.width(),
                native.height(),
                native.rgba8().to_vec(),
            )
            .unwrap();
            field.set_presentation_geometry(Err(Refusal::Pending));
            shared
                .submit(ordinary_job(&control, &field, key, generation))
                .unwrap();
            field
        };
        let timeout = Duration::from_secs(60);
        let (started, entered) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel(1);
        let first = submit(1);
        let mut render = super::super::worker_renderer(Arc::clone(shared));
        shared.start_fenced_tasks(
            move |task| {
                if matches!(&task, worker::WorkerTask::Ordinary(job) if job.geometry.generation == 1) {
                    let start = Instant::now();
                    started.send(()).unwrap();
                    blocked.recv_timeout(timeout).unwrap();
                    std::thread::sleep(Duration::from_millis(65).saturating_sub(start.elapsed()));
                }
                render(task)
            },
            Submission::retire,
        ).unwrap();
        entered.recv_timeout(timeout).unwrap();
        // The job is pinned in the running slot. A 2 ms wait per take would
        // cost at least 64 ms here, even on a completely idle host.
        let start = Instant::now();
        for _ in 0..32 {
            assert!(control.take_completed_for(&first).is_none());
        }
        assert!(start.elapsed() < Duration::from_millis(48));
        // The running job cannot publish until every producer probe completes.
        // Replacing the pending slot must never wait for that job to return.
        let mut previous = first;
        for generation in 2..=6 {
            let current = submit(generation);
            assert!(control.take_completed_for(&previous).is_none());
            if generation > 2 {
                assert_eq!(
                    control.wait_for_field(&previous, Duration::ZERO),
                    Err(Refusal::Superseded)
                );
            }
            previous = current;
        }
        release.send(()).unwrap();
        assert!(control.wait_until_worker_idle(timeout));
        let newest = control.take_completed_for(&previous).unwrap();
        assert!(newest.same_native_field(&previous));
        let high = newest.presentation_geometry().unwrap();
        assert_eq!(high.scale(), 4);
        assert!(high.resident_image().is_some());
        assert_eq!(control.finished_images(), 2);
        assert!(control.take_completed().is_none());
        assert_eq!(control.unretired_reuses(), 0);
        assert_eq!(control.ready_overwrites(), 0);
        shared.close();
    }

    #[test]
    fn ordinary_compose_refuses_over_budget_before_any_growth() {
        let (device, queue, timeout) = device();
        let mut composer = GpuComposer::new(&device, &queue, timeout);
        let (field, key) = field(&scenes()[0]);
        let mut tables = detail::tables(&field, key, 4, PresentationComposeMode::Direct).unwrap();
        // An 8192-square RGBA8 output alone would consume the entire 256 MiB.
        // Only the admission dimensions are needed: no upload may be attempted.
        tables.output_width = 2048;
        tables.native_height = 2048;
        let base = composer.aux_resident_bytes();
        let result = composer.prepare_visible(
            NativeComposeInput::HostBytes(field.rgba8()),
            &tables,
            4,
            0..field.width(),
            None,
            false,
        );
        assert!(matches!(
            result,
            Err(ComposePoolError::AuxBudgetExceeded {
                requested: ORDINARY_COMPOSE_BYTES,
                cap: ORDINARY_COMPOSE_BYTES,
                ..
            })
        ));
        assert!(composer.pool.is_empty());
        assert_eq!(composer.aux_resident_bytes(), base);
    }

    #[test]
    fn compose_budget_counts_growth_before_allocating_or_reusing_output() {
        let (device, queue, timeout) = device();
        let mut composer = GpuComposer::new(&device, &queue, timeout);
        let (field, key) = field(&scenes()[0]);
        let tables = detail::tables(&field, key, 4, PresentationComposeMode::Direct).unwrap();
        let base = composer.aux_resident_bytes();
        let output_bytes = u64::from(tables.output_width) * u64::from(tables.native_height) * 64;
        let total = base
            + output_bytes
            + field.rgba8().len() as u64
            + 4 * (tables.xs.len() + tables.ys.len()) as u64;
        let prepare = |composer: &mut GpuComposer, external, cap| {
            composer.prepare_visible_pooled(
                NativeComposeInput::HostBytes(field.rgba8()),
                &tables,
                4,
                0..field.width(),
                None,
                false,
                external,
                cap,
            )
        };
        assert!(matches!(
            prepare(&mut composer, 1, total),
            Err(ComposePoolError::AuxBudgetExceeded { .. })
        ));
        assert_eq!(composer.aux_resident_bytes(), base);
        let first = prepare(&mut composer, 0, total).unwrap();
        let texture = first.output.texture().clone();
        drop(first);
        assert_eq!(composer.aux_resident_bytes(), total);
        assert!(matches!(
            prepare(&mut composer, 1, total),
            Err(ComposePoolError::AuxBudgetExceeded { .. })
        ));
        assert!(matches!(
            prepare(&mut composer, u64::MAX, u64::MAX),
            Err(ComposePoolError::AuxBudgetExceeded { .. })
        ));
        let next = prepare(&mut composer, 0, total).unwrap();
        assert_eq!(next.output.texture(), &texture);
    }

    #[test]
    fn compose_pool_holds_discarded_output_until_fence_and_reuses_storage() {
        let (device, queue, timeout) = device();
        let mut composer = GpuComposer::new(&device, &queue, timeout);
        let scene = scenes().remove(0);
        let (field, key) = field(&scene);
        let tables = detail::tables(&field, key, 4, PresentationComposeMode::Direct).unwrap();
        let raster = geometry_texture(
            &device,
            &queue,
            tables.geometry_width,
            tables.geometry_height,
            &(scene.geometry)(4),
        );
        let prepare = |composer: &mut GpuComposer| {
            composer.prepare_visible_pooled(
                NativeComposeInput::HostBytes(field.rgba8()),
                &tables,
                4,
                0..field.width(),
                None,
                false,
                0,
                super::super::motion::MAX_MOTION_AUX_BYTES,
            )
        };
        let held: Vec<_> = (1..POOLED_OUTPUTS)
            .map(|_| prepare(&mut composer).unwrap())
            .collect();
        let last = prepare(&mut composer).unwrap();
        let handles = last.bind_inputs.clone();
        let texture = last.output.texture().clone();
        let mut encoder =
            TimedEncoder::untimed(device.create_command_encoder(&Default::default()));
        let fence = composer.encode(&mut encoder, &raster, &last);
        drop(last);
        let bytes = composer.aux_resident_bytes();
        assert!(matches!(
            prepare(&mut composer),
            Err(ComposePoolError::PoolBusy)
        ));
        assert_eq!(composer.aux_resident_bytes(), bytes);
        queue.submit([encoder.finish()]);
        fence.retire().unwrap();
        let pipeline = composer.direct_pipeline().clone();
        for _ in 0..10 {
            let next = prepare(&mut composer).unwrap();
            assert_eq!(next.output.texture(), &texture);
            assert_eq!(next.bind_inputs, handles);
            composer.submit(&raster, &next).retire().unwrap();
            assert_eq!(composer.direct_pipeline(), &pipeline);
            assert_eq!(composer.aux_resident_bytes(), bytes);
        }
        drop(held);
    }

    #[test]
    fn required_host_gpu_compose_matches_cpu_compose_byte_for_byte() {
        let (device, queue, poll_timeout) = device();
        let mut composer = GpuComposer::new(&device, &queue, poll_timeout);
        for scene in scenes() {
            let (field, key) = field(&scene);
            for scale in [2, 4] {
                let geometry = (scene.geometry)(scale);
                let cpu = detail::compose(&field, key, scale, &geometry)
                    .unwrap_or_else(|refusal| panic!("{}: {refusal:?}", scene.name));
                let tables =
                    detail::tables(&field, key, scale, PresentationComposeMode::NativeMean)
                        .unwrap();
                let raster = geometry_texture(
                    &device,
                    &queue,
                    tables.geometry_width,
                    tables.geometry_height,
                    &geometry,
                );
                let prepared = composer.prepare(field.rgba8(), &tables, scale);
                composer.submit(&raster, &prepared);
                let gpu = prepared.output.read_rgba8().unwrap();
                assert_eq!(
                    (cpu.width(), cpu.height(), cpu.origin()),
                    (
                        prepared.output.texture().width(),
                        prepared.output.texture().height(),
                        tables.origin
                    ),
                    "{} at {scale}x",
                    scene.name
                );
                if let Some(at) = cpu.rgba8().iter().zip(&gpu).position(|(a, b)| a != b) {
                    let pixel = at / 4;
                    let width = cpu.width() as usize;
                    panic!(
                        "{} at {scale}x: first mismatch at ({}, {}): cpu {:?} gpu {:?}",
                        scene.name,
                        pixel % width,
                        pixel / width,
                        &cpu.rgba8()[pixel * 4..pixel * 4 + 4],
                        &gpu[pixel * 4..pixel * 4 + 4],
                    );
                }
                assert_eq!(cpu.rgba8().len(), gpu.len());
                if scene.name.contains("msaa") && scale != 8 {
                    let blended = cpu
                        .rgba8()
                        .chunks_exact(4)
                        .filter(|p| MATERIALS.iter().all(|m| p[..3] != m[..]))
                        .count();
                    assert!(blended > 0, "{} at {scale}x kept no coverage", scene.name);
                }
            }
        }
    }

    #[test]
    fn direct_scanout_preserves_native_pixels_beyond_the_replayed_target() {
        let (device, queue, timeout) = device();
        let mut composer = GpuComposer::new(&device, &queue, timeout);
        let scene = Scene {
            name: "offset scanout",
            native: (8, 6),
            target: (8, 6),
            origin_row: 1,
            x_scale: (1024 << 16) | 1024,
            y_scale: 1024,
            native_rgba8: image(8, 6, |x, y| [x as u8, y as u8, 80, 77]),
            geometry: Box::new(|s| image(8 * s, 6 * s, |x, y| [x as u8, y as u8, 200, 255])),
        };
        let (field, key) = field(&scene);
        for scale in [2, 4] {
            let geometry = (scene.geometry)(scale);
            let tables =
                detail::tables(&field, key, scale, PresentationComposeMode::Direct).unwrap();
            let raster = geometry_texture(&device, &queue, 8 * scale, 6 * scale, &geometry);
            let prepared = composer.prepare(field.rgba8(), &tables, scale);
            composer.submit(&raster, &prepared);
            let actual = prepared.output.read_rgba8().unwrap();
            let expected = image(8 * scale, 6 * scale, |x, y| {
                if x / scale >= 7 || y / scale >= 5 {
                    [(x / scale) as u8, (y / scale) as u8, 80, 77]
                } else {
                    [(x + scale) as u8, (y + scale) as u8, 200, 77]
                }
            });
            assert_eq!(actual, expected);
            let cpu = detail::compose_direct(&field, key, scale, &geometry).unwrap();
            assert_eq!(cpu.rgba8(), expected);
            assert!(
                detail::tables(&field, key, scale, PresentationComposeMode::NativeMean).is_err()
            );
        }
    }

    /// Direct compose at every density, over every scene: the GPU output
    /// equals `detail::compose_direct` byte for byte, including the
    /// clamped-border, origin-offset and VI-phase scene's bilinear axes.
    #[test]
    fn required_host_gpu_direct_compose_matches_cpu_byte_for_byte() {
        let (device, queue, poll_timeout) = device();
        let mut composer = GpuComposer::new(&device, &queue, poll_timeout);
        let mut blended = 0usize;
        for scene in scenes() {
            let (field, key) = field(&scene);
            for scale in [2, 4, 8] {
                let geometry = (scene.geometry)(scale);
                let cpu = detail::compose_direct(&field, key, scale, &geometry)
                    .unwrap_or_else(|refusal| panic!("{}: {refusal:?}", scene.name));
                let tables =
                    detail::tables(&field, key, scale, PresentationComposeMode::Direct).unwrap();
                let raster = geometry_texture(
                    &device,
                    &queue,
                    tables.geometry_width,
                    tables.geometry_height,
                    &geometry,
                );
                let prepared = composer.prepare(field.rgba8(), &tables, scale);
                composer.submit(&raster, &prepared);
                let gpu = prepared.output.read_rgba8().unwrap();
                assert_eq!(
                    (cpu.width(), cpu.height(), cpu.origin()),
                    (
                        prepared.output.texture().width(),
                        prepared.output.texture().height(),
                        tables.origin
                    ),
                    "{} at {scale}x",
                    scene.name
                );
                if let Some(at) = cpu.rgba8().iter().zip(&gpu).position(|(a, b)| a != b) {
                    let pixel = at / 4;
                    let width = cpu.width() as usize;
                    panic!(
                        "{} direct at {scale}x: first mismatch at ({}, {}): cpu {:?} gpu {:?}",
                        scene.name,
                        pixel % width,
                        pixel / width,
                        &cpu.rgba8()[pixel * 4..pixel * 4 + 4],
                        &gpu[pixel * 4..pixel * 4 + 4],
                    );
                }
                assert_eq!(cpu.rgba8().len(), gpu.len());
                if tables.xs.chunks_exact(2).any(|tap| tap[1] != 0) {
                    blended += 1;
                }
            }
        }
        assert!(blended > 0, "no scene exercised a fractional VI tap");
    }

    #[test]
    fn native_mean_tables_refuse_8x() {
        let scene = scenes().into_iter().find(|s| s.name == "gradient").unwrap();
        let (field, key) = field(&scene);
        assert_eq!(
            detail::tables(&field, key, 8, PresentationComposeMode::NativeMean).err(),
            Some(fn64_render::PresentationGeometryUnavailable::UnsupportedScanout)
        );
        assert!(detail::tables(&field, key, 8, PresentationComposeMode::Direct).is_ok());
    }

    #[test]
    fn required_host_resident_native_texture_matches_host_bytes() {
        let (device, queue, poll_timeout) = device();
        let mut composer = GpuComposer::new(&device, &queue, poll_timeout);
        let (width, height) = (64u32, 16u32);
        let native_rgba8 = image(width, height, |x, y| {
            opaque(
                MATERIALS[((x / 4 + y / 3 * 5) as usize) % MATERIALS.len()],
                255,
            )
        });
        let scene = Scene {
            name: "aligned resident native",
            native: (width, height),
            target: (width, height),
            origin_row: 0,
            x_scale: 1024,
            y_scale: 1024,
            native_rgba8: native_rgba8.clone(),
            geometry: Box::new(move |s| {
                image(width * s, height * s, move |x, y| {
                    let (nx, ny) = (x / s, y / s);
                    opaque(
                        MATERIALS[((nx / 4 + ny / 3 * 5 + 1) as usize) % MATERIALS.len()],
                        0,
                    )
                })
            }),
        };
        let (field, key) = field(&scene);
        let resident_native = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("test-resident-native"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            resident_native.as_image_copy(),
            &native_rgba8,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            resident_native.size(),
        );
        // Mark a few pixels in a partial CPU overlay mask as well.
        let mut overlay_mask = vec![0u32; (width * height).div_ceil(32) as usize];
        overlay_mask[0] = 0b0001_0101;

        for mode in [
            PresentationComposeMode::Direct,
            PresentationComposeMode::NativeMean,
        ] {
            for scale in [2u32, 4] {
                let geometry = (scene.geometry)(scale);
                let tables = detail::tables(&field, key, scale, mode).unwrap();
                let raster = geometry_texture(
                    &device,
                    &queue,
                    tables.geometry_width,
                    tables.geometry_height,
                    &geometry,
                );
                let visible = 0..tables.native_width;
                let prepared_host = composer
                    .prepare_visible(
                        NativeComposeInput::HostBytes(field.rgba8()),
                        &tables,
                        scale,
                        visible.clone(),
                        Some(&overlay_mask),
                        false,
                    )
                    .unwrap();
                composer.submit(&raster, &prepared_host);
                let expected = prepared_host.output.read_rgba8().unwrap();

                let prepared_resident = composer
                    .prepare_visible(
                        NativeComposeInput::ResidentTexture(&resident_native),
                        &tables,
                        scale,
                        visible,
                        Some(&overlay_mask),
                        false,
                    )
                    .unwrap();
                composer.submit(&raster, &prepared_resident);
                let actual = prepared_resident.output.read_rgba8().unwrap();
                assert_eq!(
                    actual, expected,
                    "resident native texture path must match host bytes for {mode:?} at {scale}x"
                );
            }
        }
    }

    #[test]
    fn gpu_device_token_distinguishes_separate_wgpu_instances() {
        let (device_a, queue_a, timeout_a) = device();
        let (device_b, queue_b, timeout_b) = device();
        let composer_a = GpuComposer::new(&device_a, &queue_a, timeout_a);
        let composer_b = GpuComposer::new(&device_b, &queue_b, timeout_b);
        assert_ne!(
            composer_a.device_token, composer_b.device_token,
            "separate wgpu::Instance devices must never share a GpuDeviceToken even when DeviceId collides"
        );
    }
}

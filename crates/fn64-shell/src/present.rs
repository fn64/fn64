//! The window presentation surface: one `wgpu::Surface`, one staging texture
//! the guest field is uploaded into, one fullscreen blit per presented field.
//!
//! This replaces the `pixels` crate, which provided exactly this shape but
//! pinned wgpu 0.19 while `fn64-render-wgpu` builds on wgpu 30 -- so the
//! workspace compiled two wgpu, two naga, and two `objc2` trees, and the old
//! tree dragged in `block 0.1.6`, which rustc flags as future-incompatible.
//! This module owns the device and texture. The fullscreen triangle, 4:3
//! viewport and player-selected display filter live in `zoom_fill.rs`.
//!
//! **The upload path is deliberately the same shape `pixels` used**: the
//! caller writes tightly-packed RGBA8888 into a CPU-side staging buffer
//! ([`Presenter::frame_mut`]) and one `write_texture` per presented field
//! moves it to the GPU. The guest field's bytes are therefore unchanged by
//! this port -- the frame tripwire hashes that CPU buffer, upstream of every
//! GPU object here.
//!
//! ## Device-resident geometry fields
//!
//! An enhanced (2x/4x) geometry field is composed on this presenter's own
//! device: [`Presenter::new`] requests the features and limits presentation
//! geometry needs and `main.rs` attaches the device to the geometry worker.
//! [`Presenter::stage_geometry`] then records a texture-to-texture copy of
//! the composed image's visible columns into the staging texture, encoded by
//! the next submitted render; no host buffer or `write_texture` is involved.
//! The composed texture is `Rgba8Unorm` holding the same sRGB-encoded bytes
//! the CPU path uploads, and the copy into the `Rgba8UnormSrgb` staging
//! texture is a raw byte copy (WebGPU allows copies between formats that
//! differ only in their sRGB suffix), so sampling and gamma are unchanged.
//! Diagnostics that need host bytes call [`Presenter::staged_rgba8`], which
//! reads the device image back only on that request.
//!
//! ## Gamma: both ends of the blit must be sRGB
//!
//! The staging texture is `Rgba8UnormSrgb`, matching what `pixels` created,
//! so sampling it decodes sRGB -> linear. **The surface must therefore also
//! be an sRGB format**, so that writing the fragment result re-encodes
//! linear -> sRGB and the two cancel. Configure a non-sRGB surface instead
//! and the decode is never undone: every presented pixel is output darker
//! (a mid-grey 0x80 lands near 0x37).
//!
//! This is not hypothetical and it is not something the frame tripwire can
//! catch -- the tripwire hashes the CPU buffer above, upstream of both the
//! texture and the surface. It was a live defect in the first cut of this
//! module, which took `capabilities.formats.first()`: wgpu-hal's Metal
//! adapter lists `Bgra8Unorm` BEFORE `Bgra8UnormSrgb`
//! (`wgpu-hal-30.0.0/src/metal/adapter.rs:433-436`), so `.first()` selected
//! the non-sRGB variant on every macOS run. `pixels` did not have the bug
//! because its builder searched for an sRGB format explicitly
//! (`pixels-0.15.0/src/builder.rs:287-293`:
//! `.find(|format| format.is_srgb()).unwrap_or(&Bgra8UnormSrgb)`).
//! [`select_surface_format`] is that search, kept as a named function so it
//! can be tested without a GPU.

mod acquisition;

enum SurfaceAccess {
    Blocking {
        surface: std::sync::Arc<wgpu::Surface<'static>>,
        needs_reconfigure: bool,
    },
    Nonblocking(acquisition::Acquisition<wgpu::CurrentSurfaceTexture>),
}

/// Why a presentation could not be formed or submitted. Presentation is a
/// loud failure path in this shell: `main.rs` prints the reason and, for
/// setup, exits rather than running a window that shows nothing.
#[derive(Debug, thiserror::Error)]
pub enum PresentError {
    /// No adapter, device, or surface could be created for this window.
    #[error("presentation setup failed: {0}")]
    Setup(String),
    /// The swapchain could not hand out a texture this frame, for a reason
    /// that is not the ordinary reconfigure-and-retry case.
    #[error("surface acquisition failed: {0}")]
    Surface(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresentOutcome {
    Presented,
    PresentedBeforeReconfigure,
    Skipped,
}

impl PresentOutcome {
    pub(crate) fn submitted(self) -> bool {
        self != Self::Skipped
    }
}

/// The window's presentation resources.
///
/// Field order matters for drop: wgpu requires the surface to be dropped
/// before the device it was created from, and Rust drops struct fields in
/// declaration order.
pub struct Presenter {
    surface: SurfaceAccess,
    backend: wgpu::Backend,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_format: wgpu::TextureFormat,
    surface_color_space: wgpu::SurfaceColorSpace,
    output_encoding: fn64_render_wgpu::PostOutputEncoding,
    hdr_mode: fn64_render_wgpu::PresentationHdrMode,
    hdr_active: bool,
    surface_formats: Vec<wgpu::TextureFormat>,
    surface_format_caps: Vec<wgpu::SurfaceFormatCapabilities>,
    surface_size: (u32, u32),
    occluded: bool,
    /// The staging texture the guest field is uploaded into. Its extent is
    /// the VI field's sample dimensions, NOT the window's.
    texture: wgpu::Texture,
    texture_size: (u32, u32),
    /// CPU-side tightly-packed RGBA8888 of the pending field. Owned here so
    /// `frame_mut`/`render` keep the previous presenter's call shape.
    frame: Vec<u8>,
    staged: Staged,
    adapter_info: wgpu::AdapterInfo,
    /// Whether the device meets presentation geometry's requirements.
    geometry_device: bool,
    dock: Option<crate::couch_dock::CouchDock>,
}

/// Where the staged field's bytes live.
enum Staged {
    /// `frame`, uploaded by every submitted render.
    Host,
    /// A device image not yet copied into `texture`. Holding it keeps the
    /// composer from reusing the texture before the copy is submitted.
    PendingCopy(std::sync::Arc<dyn fn64_render::ResidentPresentationImage>),
    /// Already in `texture`; `frame` is stale.
    Device,
}

/// Choose the swapchain format, preferring an sRGB one.
///
/// The staging texture is sRGB, so sampling decodes to linear; only an sRGB
/// surface re-encodes on write and makes the pair cancel. See the module doc
/// "Gamma" section -- picking the adapter's first-listed format instead is
/// the exact defect this function exists to prevent, because Metal lists the
/// non-sRGB variant first.
///
/// Returns `None` only for an empty list, which means the surface is
/// unusable. Falling back to `formats[0]` when nothing is sRGB is
/// deliberate: a surface offering no sRGB format at all is a configuration
/// this shell has never seen, and presenting slightly wrong beats refusing
/// to open a window.
#[cfg(test)]
fn select_surface_format(formats: &[wgpu::TextureFormat]) -> Option<wgpu::TextureFormat> {
    let chosen = formats
        .iter()
        .copied()
        .find(|format| format.is_srgb())
        .or_else(|| formats.first().copied())?;
    debug_assert!(
        chosen.is_srgb() || !formats.iter().any(|format| format.is_srgb()),
        "an sRGB surface format was offered but a non-sRGB one was chosen: \
         the sRGB staging texture's decode would never be re-encoded, \
         darkening every presented pixel (chosen {chosen:?}, offered {formats:?})"
    );
    Some(chosen)
}

#[cfg(test)]
mod tests {
    use super::select_surface_format;
    use wgpu::TextureFormat;

    /// The exact list wgpu-hal's Metal adapter reports, in its own order
    /// (`wgpu-hal-30.0.0/src/metal/adapter.rs:433-436`). Taking `.first()`
    /// here is what shipped a darkened picture; the sRGB variant is second.
    #[test]
    fn prefers_the_srgb_format_even_when_a_linear_one_is_listed_first() {
        let metal_order = [
            TextureFormat::Bgra8Unorm,
            TextureFormat::Bgra8UnormSrgb,
            TextureFormat::Rgba16Float,
        ];
        assert_eq!(
            select_surface_format(&metal_order),
            Some(TextureFormat::Bgra8UnormSrgb)
        );
        assert_ne!(
            select_surface_format(&metal_order),
            metal_order.first().copied(),
            "selecting the first-listed format is the defect this guards"
        );
    }

    #[test]
    fn keeps_an_srgb_format_that_is_already_first() {
        assert_eq!(
            select_surface_format(&[TextureFormat::Bgra8UnormSrgb, TextureFormat::Bgra8Unorm]),
            Some(TextureFormat::Bgra8UnormSrgb)
        );
    }

    /// No sRGB option is not a reason to refuse to open a window.
    #[test]
    fn falls_back_to_the_first_format_when_none_is_srgb() {
        assert_eq!(
            select_surface_format(&[TextureFormat::Rgba16Float, TextureFormat::Bgra8Unorm]),
            Some(TextureFormat::Rgba16Float)
        );
    }

    #[test]
    fn unavailable_drawables_skip_the_upload_and_reconfigure_only_when_needed() {
        use wgpu::CurrentSurfaceTexture::{Lost, Occluded, Outdated, Timeout, Validation};

        for (acquisition, should_configure, error) in [
            (Occluded, false, None),
            (Timeout, false, None),
            (Lost, false, Some("surface lost; recreation required")),
            (Outdated, true, None),
            (Validation, false, Some("validation")),
        ] {
            let mut configured = false;
            let result = super::render_acquired(
                acquisition,
                || configured = true,
                |_| panic!("an unavailable drawable must never stage a field or submit a draw"),
            );
            assert_eq!(configured, should_configure);
            if let Some(expected) = error {
                assert!(matches!(
                    result,
                    Err(super::PresentError::Surface(actual)) if actual == expected
                ));
            } else {
                assert_eq!(result.unwrap(), super::PresentOutcome::Skipped);
            }
        }
    }

    #[test]
    fn an_empty_capability_list_selects_nothing() {
        assert_eq!(select_surface_format(&[]), None);
    }
}

impl Presenter {
    /// Create the surface for `window` with a `width`x`height` guest field.
    ///
    /// Blocks on adapter and device request. This runs once, during
    /// `resumed`, before any guest time has been established.
    pub fn new(
        window: std::sync::Arc<winit::window::Window>,
        width: u32,
        height: u32,
    ) -> Result<Self, PresentError> {
        let (surface_width, surface_height) = {
            let size = window.inner_size();
            (size.width.max(1), size.height.max(1))
        };
        // The same backend set `fn64-render-wgpu` selects, so the window's
        // surface and the renderer's device come from one instance family.
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::METAL | wgpu::Backends::VULKAN | wgpu::Backends::DX12,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance
            .create_surface(window)
            .map_err(|e| PresentError::Setup(format!("create_surface: {e}")))?;
        let adapter = pollster_block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::default(),
            force_fallback_adapter: false,
            compatible_surface: Some(&surface),
            apply_limit_buckets: false,
        }))
        .map_err(|e| PresentError::Setup(format!("request_adapter: {e}")))?;
        // Presentation geometry composes on this device when the adapter can
        // carry it; otherwise geometry keeps its own device and is read back.
        let (geometry_features, geometry_limits) =
            fn64_render_wgpu::PresentationGeometryControl::shared_device_requirements();
        let geometry_device = adapter.features().contains(geometry_features)
            && geometry_limits.check_limits(&adapter.limits());
        let (required_features, required_limits) = if geometry_device {
            (geometry_features, geometry_limits)
        } else {
            (wgpu::Features::empty(), wgpu::Limits::downlevel_defaults())
        };
        let (device, queue) = pollster_block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("fn64 presentation device"),
            required_features,
            required_limits: required_limits.using_resolution(adapter.limits()),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::Off,
        }))
        .map_err(|e| PresentError::Setup(format!("request_device: {e}")))?;

        let capabilities = surface.get_capabilities(&adapter);
        let initial_hdr_mode = fn64_render_wgpu::PresentationHdrMode::Off;
        let selected = fn64_render_wgpu::select_surface_config(
            &capabilities.formats,
            &capabilities.format_capabilities,
            initial_hdr_mode,
        )
        .ok_or_else(|| PresentError::Setup("surface reports no supported format".into()))?;
        let surface_format = selected.format;
        // Printed because the gamma defect this guards against is invisible
        // to every automated gate the shell has (see the module doc): the
        // frame tripwire hashes the CPU field above the GPU entirely. A
        // reader with a darkened picture can check this one line instead of
        // bisecting.
        println!(
            "[fn64-shell] presentation surface format: {surface_format:?} (srgb={}, color_space={:?}, hdr={}) \
             from {} offered",
            surface_format.is_srgb(),
            selected.color_space,
            selected.hdr_active,
            capabilities.formats.len()
        );
        if !geometry_device {
            println!(
                "[fn64-shell] presentation device lacks geometry's features or limits; \
                 enhanced fields will be read back from a separate device"
            );
        }

        let (width, height) = (width.max(1), height.max(1));
        let texture = Self::make_texture(&device, width, height);
        let mut presenter = Self {
            surface: SurfaceAccess::Blocking {
                surface: std::sync::Arc::new(surface),
                needs_reconfigure: true,
            },
            backend: adapter.get_info().backend,
            adapter_info: adapter.get_info(),
            geometry_device,
            dock: None,
            staged: Staged::Host,
            device,
            queue,
            surface_format,
            surface_color_space: selected.color_space,
            output_encoding: selected.output_encoding,
            hdr_mode: initial_hdr_mode,
            hdr_active: selected.hdr_active,
            surface_formats: capabilities.formats,
            surface_format_caps: capabilities.format_capabilities,
            surface_size: (surface_width, surface_height),
            occluded: false,
            texture,
            texture_size: (width, height),
            frame: vec![0u8; (width as usize) * (height as usize) * 4],
        };
        presenter.configure_surface();
        Ok(presenter)
    }

    fn make_texture(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64 presented guest field"),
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
        })
    }

    fn surface_config(&self) -> wgpu::SurfaceConfiguration {
        wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: self.surface_format,
            width: self.surface_size.0,
            height: self.surface_size.1,
            present_mode: wgpu::PresentMode::Fifo,
            color_space: self.surface_color_space,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        }
    }

    fn configure_surface(&mut self) {
        let config = self.surface_config();
        match &mut self.surface {
            SurfaceAccess::Blocking {
                surface,
                needs_reconfigure,
            } => {
                *needs_reconfigure =
                    !acquisition::configure_surface(surface, &self.device, &config);
            }
            SurfaceAccess::Nonblocking(worker) => worker.reconfigure(
                self.surface_size,
                self.surface_format,
                self.surface_color_space,
            ),
        }
    }

    pub(crate) fn enable_nonblocking_acquisition(&mut self) -> Result<(), PresentError> {
        if !self.supports_worker_presentation() {
            return Ok(());
        }
        let SurfaceAccess::Blocking {
            surface,
            needs_reconfigure,
        } = &self.surface
        else {
            return Ok(());
        };
        let surface = std::sync::Arc::clone(surface);
        let device = self.device.clone();
        let mut config = self.surface_config();
        let mut generation = (!*needs_reconfigure).then_some(0);
        let worker = acquisition::Acquisition::new(
            self.surface_size,
            self.surface_format,
            self.surface_color_space,
            self.occluded,
            move |request| {
                if generation != Some(request.generation) {
                    (config.width, config.height) = request.size;
                    config.format = request.format;
                    config.color_space = request.color_space;
                    if !acquisition::configure_surface(&surface, &device, &config) {
                        return wgpu::CurrentSurfaceTexture::Timeout;
                    }
                    generation = Some(request.generation);
                }
                acquisition::acquire_surface(&surface, &device)
            })?;
        worker.prefetch();
        self.surface = SurfaceAccess::Nonblocking(worker);
        Ok(())
    }

    pub(crate) fn supports_worker_presentation(&self) -> bool {
        cfg!(target_os = "macos") && self.backend == wgpu::Backend::Metal
    }

    pub(crate) fn set_occluded(&mut self, occluded: bool) {
        self.occluded = occluded;
        if let SurfaceAccess::Nonblocking(worker) = &self.surface {
            worker.set_occluded(occluded);
        }
    }

    pub(crate) fn set_dock(&mut self, dock: crate::couch_dock::CouchDock) {
        self.dock = Some(dock);
    }

    pub(crate) fn dock_mut(&mut self) -> Option<&mut crate::couch_dock::CouchDock> {
        self.dock.as_mut()
    }

    /// See [`crate::couch_dock::CouchDock::game_area`].
    pub(crate) fn game_area(
        &self,
        surface: (u32, u32),
        shape: crate::video_config::FrameShape,
    ) -> Option<fn64_ui::couch::ViewportRect> {
        self.dock.as_ref()?.game_area(surface, shape)
    }

    /// Sample the current staged frame for the Couch Drawer's live "now"
    /// preview (no-op when the drawer is closed or not on the Saves tab).
    pub(crate) fn sample_live_preview(&mut self, frame_seq: u64) -> bool {
        let Some(dock) = self.dock.as_mut() else {
            return false;
        };
        if !dock.wants_live_preview() {
            return false;
        }
        let (width, height) = self.texture_size;
        let staged = &self.staged;
        let frame = &self.frame;
        let device = &self.device;
        let queue = &self.queue;
        let texture = &self.texture;
        dock.sample_preview(std::time::Instant::now(), frame_seq, || {
            let bytes = match staged {
                Staged::Host => std::borrow::Cow::Borrowed(frame.as_slice()),
                Staged::PendingCopy(image) => {
                    let composed = image
                        .as_any()
                        .downcast_ref::<fn64_render_wgpu::GpuComposedImage>()
                        .expect("stage_geometry admits only composed textures")
                        .texture();
                    read_texture_rgba8(device, queue, composed, width, height)
                        .ok()
                        .map(std::borrow::Cow::Owned)?
                }
                Staged::Device => read_texture_rgba8(device, queue, texture, width, height)
                    .ok()
                    .map(std::borrow::Cow::Owned)?,
            };
            Some((width, height, bytes))
        })
    }

    /// Capture a single 160x120 thumbnail from the currently staged frame (for
    /// an explicit Save, Load, or Undo action).
    pub(crate) fn capture_thumbnail(&self) -> Option<crate::save_preview::Thumbnail> {
        let (width, height) = self.texture_size;
        let rgba = self.staged_rgba8().ok()?;
        crate::save_preview::Thumbnail::downscale_from(&rgba, width, height)
    }

    /// Run one Couch Drawer frame. The next presentation paints it.
    pub(crate) fn run_dock(
        &mut self,
        size: (u32, u32),
        scale: f32,
        host: &crate::couch_dock::DockHost<'_>,
    ) -> (Vec<fn64_ui::couch::CouchCommand>, bool) {
        let Some(dock) = self.dock.as_mut() else {
            return (Vec::new(), false);
        };
        dock.run(
            &self.device,
            &self.queue,
            self.surface_format,
            size,
            scale,
            host,
        )
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// The format the swapchain hands out, which is what any pipeline
    /// rendering into it must declare as its colour target.
    pub fn surface_texture_format(&self) -> wgpu::TextureFormat {
        self.surface_format
    }

    /// The transfer encoding matching the active swapchain color space.
    pub fn output_encoding(&self) -> fn64_render_wgpu::PostOutputEncoding {
        self.output_encoding
    }

    /// Whether the active presentation surface actually negotiated HDR output.
    pub fn hdr_active(&self) -> bool {
        self.hdr_active
    }

    /// Negotiate SDR vs HDR swapchain formatting from the surface's reported
    /// capabilities and reconfigure the swapchain if the format or color space
    /// changed. Returns `true` when the swapchain configuration changed.
    pub fn set_hdr_mode(&mut self, hdr_mode: fn64_render_wgpu::PresentationHdrMode) -> bool {
        if self.hdr_mode == hdr_mode {
            return false;
        }
        self.hdr_mode = hdr_mode;
        let Some(selected) = fn64_render_wgpu::select_surface_config(
            &self.surface_formats,
            &self.surface_format_caps,
            hdr_mode,
        ) else {
            return false;
        };
        let changed = selected.format != self.surface_format
            || selected.color_space != self.surface_color_space
            || selected.output_encoding != self.output_encoding
            || selected.hdr_active != self.hdr_active;
        if changed {
            self.surface_format = selected.format;
            self.surface_color_space = selected.color_space;
            self.output_encoding = selected.output_encoding;
            self.hdr_active = selected.hdr_active;
            println!(
                "[fn64-shell] presentation surface reconfigured: {:?} (color_space={:?}, hdr={})",
                self.surface_format, self.surface_color_space, self.hdr_active
            );
            self.configure_surface();
        }
        changed
    }

    /// The device presentation geometry should compose on, or `None` when
    /// this adapter cannot carry it.
    pub(crate) fn geometry_device(&self) -> Option<(wgpu::Device, wgpu::Queue, wgpu::AdapterInfo)> {
        self.geometry_device.then(|| {
            (
                self.device.clone(),
                self.queue.clone(),
                self.adapter_info.clone(),
            )
        })
    }

    /// The CPU-side RGBA8888 staging buffer for the next presented field;
    /// writing it makes the host bytes the staged field again.
    pub fn frame_mut(&mut self) -> &mut [u8] {
        self.staged = Staged::Host;
        &mut self.frame
    }

    /// Stage the leftmost `width` columns of a device-resident geometry image.
    ///
    /// Returns `false`, staging nothing, when the image is not a composed
    /// texture on this presenter's device; the caller stages host bytes.
    pub(crate) fn stage_geometry(
        &mut self,
        image: &std::sync::Arc<dyn fn64_render::ResidentPresentationImage>,
        width: u32,
        height: u32,
    ) -> bool {
        let Some(composed) = image
            .as_any()
            .downcast_ref::<fn64_render_wgpu::GpuComposedImage>()
        else {
            #[cfg(feature = "field-costs")]
            fn64_runtime::field_costs::host_fallback();
            return false;
        };
        if composed.device() != &self.device {
            #[cfg(feature = "field-costs")]
            fn64_runtime::field_costs::host_fallback();
            return false;
        }
        let source = composed.texture();
        assert!(
            width <= source.width() && height == source.height(),
            "staged geometry {width}x{height} exceeds composed {}x{}",
            source.width(),
            source.height()
        );
        self.resize_buffer(width, height);
        self.staged = Staged::PendingCopy(std::sync::Arc::clone(image));
        true
    }

    fn encode_pending_copy(&self, encoder: &mut wgpu::CommandEncoder) {
        let Staged::PendingCopy(image) = &self.staged else {
            return;
        };
        let composed = image
            .as_any()
            .downcast_ref::<fn64_render_wgpu::GpuComposedImage>()
            .expect("stage_geometry admits only composed textures");
        let (width, height) = self.texture_size;
        encoder.copy_texture_to_texture(
            composed.texture().as_image_copy(),
            self.texture.as_image_copy(),
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Submit a staged device copy now, so the staging texture holds the field.
    pub(crate) fn flush_staged_copy(&mut self) {
        if !matches!(self.staged, Staged::PendingCopy(_)) {
            return;
        }
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64 staged geometry copy"),
            });
        self.encode_pending_copy(&mut encoder);
        self.queue.submit(std::iter::once(encoder.finish()));
        self.staged = Staged::Device;
    }

    /// Whether the staged field lives in host memory (`frame_mut`'s buffer).
    pub(crate) fn staged_on_host(&self) -> bool {
        matches!(self.staged, Staged::Host)
    }

    /// Tightly packed RGBA8888 of the staged field, reading a device-staged
    /// field back. Diagnostic paths only: every call on a device field waits
    /// for the GPU.
    pub(crate) fn staged_rgba8(&self) -> Result<std::borrow::Cow<'_, [u8]>, String> {
        let (width, height) = self.texture_size;
        let source = match &self.staged {
            Staged::Host => return Ok(std::borrow::Cow::Borrowed(&self.frame)),
            Staged::PendingCopy(image) => image
                .as_any()
                .downcast_ref::<fn64_render_wgpu::GpuComposedImage>()
                .expect("stage_geometry admits only composed textures")
                .texture(),
            Staged::Device => &self.texture,
        };
        read_texture_rgba8(&self.device, &self.queue, source, width, height)
            .map(std::borrow::Cow::Owned)
    }

    /// Resize the guest field. Replaces the staging texture (so any bind
    /// group sampling it must be rebuilt -- `FramePresenter` detects this by
    /// comparing texture extents) and the CPU buffer.
    pub fn resize_buffer(&mut self, width: u32, height: u32) {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == self.texture_size {
            return;
        }
        self.texture = Self::make_texture(&self.device, width, height);
        self.texture_size = (width, height);
        self.frame = vec![0u8; (width as usize) * (height as usize) * 4];
        self.staged = Staged::Host;
    }

    /// Resize the window surface. Reconfigures the swapchain.
    pub fn resize_surface(&mut self, width: u32, height: u32) {
        let size = (width.max(1), height.max(1));
        if size == self.surface_size {
            return;
        }
        self.surface_size = size;
        self.configure_surface();
    }

    /// Stage field bytes only once a drawable can consume the upload. wgpu
    /// holds queue writes until the next submit, even when the window is hidden.
    pub(crate) fn render_with<F>(&mut self, encode: F) -> Result<PresentOutcome, PresentError>
    where
        F: FnOnce(&mut wgpu::CommandEncoder, &wgpu::TextureView, &wgpu::Device, &wgpu::Queue),
    {
        if self.occluded {
            return Ok(PresentOutcome::Skipped);
        }
        if matches!(
            &self.surface,
            SurfaceAccess::Blocking {
                needs_reconfigure: true,
                ..
            }
        ) {
            self.configure_surface();
        }
        let acquisition = match &self.surface {
            SurfaceAccess::Blocking {
                needs_reconfigure: true,
                ..
            } => wgpu::CurrentSurfaceTexture::Timeout,
            SurfaceAccess::Blocking { surface, .. } => {
                acquisition::acquire_surface(surface, &self.device)
            }
            SurfaceAccess::Nonblocking(worker) => match worker.take_or_request()? {
                Some(frame) => frame,
                None => return Ok(PresentOutcome::Skipped),
            },
        };
        let mut reconfigure = false;
        let outcome = render_acquired(
            acquisition,
            || reconfigure = true,
            |surface_texture| {
                let (width, height) = self.texture_size;
                let mut encoder =
                    self.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("fn64 presentation encoder"),
                        });
                #[cfg(feature = "field-costs")]
                let transfer = match self.staged {
                    Staged::Host => fn64_runtime::field_costs::upload(self.frame.len()),
                    Staged::PendingCopy(_) => fn64_runtime::field_costs::picture(
                        fn64_runtime::field_costs::Picture::Stage,
                    ),
                    Staged::Device => None,
                };
                match self.staged {
                    Staged::Host => self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &self.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &self.frame,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width * 4),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                    ),
                    Staged::PendingCopy(_) => self.encode_pending_copy(&mut encoder),
                    Staged::Device => {}
                }
                #[cfg(feature = "field-costs")]
                drop(transfer);
                let view = surface_texture
                    .texture
                    .create_view(&wgpu::TextureViewDescriptor::default());
                encode(&mut encoder, &view, &self.device, &self.queue);
                if let Some(dock) = self.dock.as_mut() {
                    dock.encode(&self.device, &self.queue, &mut encoder, &view);
                }
                self.queue.submit(std::iter::once(encoder.finish()));
                self.queue.present(surface_texture);
                if matches!(self.staged, Staged::PendingCopy(_)) {
                    self.staged = Staged::Device;
                }
            },
        )?;
        if let Some(dock) = self.dock.as_mut() {
            dock.finish();
        }
        if reconfigure {
            self.configure_surface();
        }
        if outcome.submitted() {
            if let SurfaceAccess::Nonblocking(worker) = &self.surface {
                worker.prefetch();
            }
        }
        Ok(outcome)
    }
}

pub(crate) fn read_texture_rgba8(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    #[cfg(feature = "field-costs")]
    let _fallback =
        fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::Fallback);
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let row = width as usize * 4;
    let pitch = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("fn64 staged field readback"),
        size: u64::from(pitch) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("fn64 staged field readback"),
    });
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pitch),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    let submission = queue.submit(std::iter::once(encoder.finish()));
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.try_send(result);
        });
    if let Some(error) = pollster_block_on(scope.pop()) {
        return Err(format!("staged field readback validation: {error}"));
    }
    #[cfg(feature = "field-costs")]
    let waiting = fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::GpuWait);
    let timeout = std::time::Duration::from_secs(10);
    device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(timeout),
        })
        .map_err(|error| format!("staged field readback poll: {error}"))?;
    receiver
        .recv_timeout(timeout)
        .map_err(|_| "staged field readback map callback was not observed".to_string())?
        .map_err(|error| format!("staged field readback map: {error}"))?;
    #[cfg(feature = "field-costs")]
    drop(waiting);
    let mapped = buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|error| format!("staged field readback range: {error}"))?;
    let mut rgba = Vec::with_capacity(row * height as usize);
    for line in mapped.chunks_exact(pitch as usize) {
        rgba.extend_from_slice(&line[..row]);
    }
    Ok(rgba)
}

fn render_acquired(
    acquisition: wgpu::CurrentSurfaceTexture,
    configure: impl FnOnce(),
    draw: impl FnOnce(wgpu::SurfaceTexture),
) -> Result<PresentOutcome, PresentError> {
    match acquisition {
        wgpu::CurrentSurfaceTexture::Success(texture) => draw(texture),
        wgpu::CurrentSurfaceTexture::Suboptimal(texture) => {
            // Release the old drawable before reconfiguring its surface.
            draw(texture);
            configure();
            return Ok(PresentOutcome::PresentedBeforeReconfigure);
        }
        wgpu::CurrentSurfaceTexture::Outdated => {
            configure();
            return Ok(PresentOutcome::Skipped);
        }
        wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
            return Ok(PresentOutcome::Skipped);
        }
        wgpu::CurrentSurfaceTexture::Validation => return Err(PresentError::Surface("validation")),
        wgpu::CurrentSurfaceTexture::Lost => {
            return Err(PresentError::Surface("surface lost; recreation required"));
        }
    }
    Ok(PresentOutcome::Presented)
}

/// Minimal executor for wgpu's futures, which complete without ever yielding
/// to a reactor on the native backends this shell builds for. Avoids taking
/// `pollster` as a dependency for three `poll` calls.
pub(super) fn pollster_block_on<F: std::future::Future>(mut future: F) -> F::Output {
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

    const VTABLE: RawWakerVTable = RawWakerVTable::new(
        |_| RawWaker::new(std::ptr::null(), &VTABLE),
        |_| {},
        |_| {},
        |_| {},
    );
    // SAFETY: the vtable's operations are all no-ops on a null pointer and
    // never dereference it, which is the documented contract for a waker
    // that is only ever cloned/woken by a completed-immediately future.
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut context = Context::from_waker(&waker);
    // SAFETY: `future` is owned by this frame and never moved after this
    // pin -- the shadowing binding makes the original inaccessible.
    let mut future = unsafe { std::pin::Pin::new_unchecked(&mut future) };
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        std::thread::yield_now();
    }
}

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
    Blocking(std::sync::Arc<wgpu::Surface<'static>>),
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
    surface_size: (u32, u32),
    occluded: bool,
    /// The staging texture the guest field is uploaded into. Its extent is
    /// the VI field's sample dimensions, NOT the window's.
    texture: wgpu::Texture,
    texture_size: (u32, u32),
    /// CPU-side tightly-packed RGBA8888 of the pending field. Owned here so
    /// `frame_mut`/`render` keep the previous presenter's call shape.
    frame: Vec<u8>,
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
        let (device, queue) = pollster_block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("fn64 presentation device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::Off,
        }))
        .map_err(|e| PresentError::Setup(format!("request_device: {e}")))?;

        let capabilities = surface.get_capabilities(&adapter);
        let surface_format = select_surface_format(&capabilities.formats)
            .ok_or_else(|| PresentError::Setup("surface reports no supported format".into()))?;
        // Printed because the gamma defect this guards against is invisible
        // to every automated gate the shell has (see the module doc): the
        // frame tripwire hashes the CPU field above the GPU entirely. A
        // reader with a darkened picture can check this one line instead of
        // bisecting.
        println!(
            "[fn64-shell] presentation surface format: {surface_format:?} (srgb={}) \
             from {} offered",
            surface_format.is_srgb(),
            capabilities.formats.len()
        );

        let (width, height) = (width.max(1), height.max(1));
        let texture = Self::make_texture(&device, width, height);
        let mut presenter = Self {
            surface: SurfaceAccess::Blocking(std::sync::Arc::new(surface)),
            backend: adapter.get_info().backend,
            device,
            queue,
            surface_format,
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
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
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
            color_space: wgpu::SurfaceColorSpace::Srgb,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        }
    }

    fn configure_surface(&mut self) {
        match &self.surface {
            SurfaceAccess::Blocking(surface) => {
                surface.configure(&self.device, &self.surface_config());
            }
            SurfaceAccess::Nonblocking(worker) => worker.reconfigure(self.surface_size),
        }
    }

    pub(crate) fn enable_nonblocking_acquisition(&mut self) -> Result<(), PresentError> {
        if !self.supports_worker_presentation() {
            return Ok(());
        }
        let SurfaceAccess::Blocking(surface) = &self.surface else {
            return Ok(());
        };
        let surface = std::sync::Arc::clone(surface);
        let device = self.device.clone();
        let mut config = self.surface_config();
        let mut generation = 0;
        let worker =
            acquisition::Acquisition::new(self.surface_size, self.occluded, move |request| {
                if generation != request.generation {
                    (config.width, config.height) = request.size;
                    surface.configure(&device, &config);
                    generation = request.generation;
                }
                surface.get_current_texture()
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

    /// The CPU-side RGBA8888 staging buffer for the next presented field.
    pub fn frame(&self) -> &[u8] {
        &self.frame
    }

    pub fn frame_mut(&mut self) -> &mut [u8] {
        &mut self.frame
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
        let acquisition = match &self.surface {
            SurfaceAccess::Blocking(surface) => surface.get_current_texture(),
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
                self.queue.write_texture(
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
                );
                let view = surface_texture
                    .texture
                    .create_view(&wgpu::TextureViewDescriptor::default());
                let mut encoder =
                    self.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("fn64 presentation encoder"),
                        });
                encode(&mut encoder, &view, &self.device, &self.queue);
                self.queue.submit(std::iter::once(encoder.finish()));
                self.queue.present(surface_texture);
            },
        )?;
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

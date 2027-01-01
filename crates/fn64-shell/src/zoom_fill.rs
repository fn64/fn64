//! Cached presenter for the shell's original-aspect, zoom-to-fill, integer
//! scaling, and composable WGSL post-processing chain.
//!
//! A fit derived from the uploaded texture extent is a square-pixel
//! assumption, but an N64 VI field's sample dimensions do not define its
//! display aspect: for example, a 639x237 field is still presented as the
//! original 4:3 picture. This presenter delegates the composable WGSL
//! post-processing chain (`ViDeblur -> FXAA -> Present resample -> optional CRT
//! -> SDR/HDR output transfer`) to [`fn64_render_wgpu::PostProcessChain`].

use crate::present::{PresentError, PresentOutcome, Presenter};
#[cfg(test)]
use crate::video_config::{AntiAliasing, DisplayFilter, FrameShape};
use crate::video_config::{ResolvedScale, VideoConfig};
pub use fn64_render_wgpu::PresentationViewport;
use std::time::{Duration, Instant};

/// Maximum scaled presentation raster extent admitted by `fn64-render-wgpu`
/// (`4096 * 2048 = 8,388,608` pixels; see `presentation_geometry.rs`).
pub const MAX_PRESENTATION_RASTER_PIXELS: u64 = 4096 * 2048;

/// Stability window before a viewport resize commits a new Auto display-fit
/// scale target. Prevents repeated geometry playback resets during interactive
/// window drag storms.
pub const AUTO_SCALE_RESIZE_DEBOUNCE: Duration = Duration::from_millis(250);

/// Result of fitting legal `{1×, 2×, 4×}` presentation scales against the
/// actual viewport, guest source extent, and [`MAX_PRESENTATION_RASTER_PIXELS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayFitDecision {
    pub scale: ResolvedScale,
    pub predicted_raster: (u32, u32),
    /// True when a higher scale fit the viewport but was rejected solely by
    /// [`MAX_PRESENTATION_RASTER_PIXELS`].
    pub capped_by_raster_budget: bool,
}

/// Predicted raster dimensions `(width, height)` for `source_size` at `scale`.
pub fn predicted_raster_size(source_size: (u32, u32), scale: ResolvedScale) -> (u32, u32) {
    let sw = source_size.0.max(1);
    let sh = source_size.1.max(1);
    let factor = scale.factor();
    (sw.saturating_mul(factor), sh.saturating_mul(factor))
}

/// Derive the guest framebuffer's logical sample dimensions from a post-VI
/// field so [`AutoScaleController`] and predicted-raster telemetry evaluate
/// display fit against the guest's 3D raster extent rather than the VI's
/// horizontally resampled output width (for example, a 320x240 guest field
/// scanned out to 640x237 with `x_scale = 0x200` has logical size 320x237,
/// a 440x330 field with `x_scale = 0x2c0, y_scale = 0x580` has 440x326, and
/// an interlaced doubled-stride 640x480i mode has 640x474).
pub fn logical_guest_source_size(field: &fn64_render::PresentedPostViField) -> (u32, u32) {
    let out_w = field.width().max(1);
    let out_h = field.height().max(1);
    let Some(regs) = field.presentation().scanout.registers() else {
        return (out_w, out_h);
    };
    let resample = regs.resample();
    let x_step = u64::from(resample.x.step_u2_10());
    let y_step = u64::from(resample.y.step_u2_10());
    let guest_w = if x_step > 0 {
        ((u64::from(out_w) * x_step + 512) / 1024).max(1) as u32
    } else {
        out_w
    };
    let guest_h = if y_step > 0 {
        let field_h = ((u64::from(out_h) * y_step + 512) / 1024).max(1) as u32;
        if resample.field.interlaced() && regs.width() >= guest_w.saturating_mul(2) {
            field_h.saturating_mul(2)
        } else {
            field_h
        }
    } else {
        out_h
    };
    (guest_w, guest_h)
}

/// Choose the highest legal `{1×, 2×, 4×}` presentation scale whose raster
/// fits both `viewport_size` and [`MAX_PRESENTATION_RASTER_PIXELS`].
pub fn compute_display_fit(
    viewport_size: (u32, u32),
    source_size: (u32, u32),
) -> DisplayFitDecision {
    let vw = viewport_size.0.max(1);
    let vh = viewport_size.1.max(1);
    let sw = source_size.0.max(1);
    let sh = source_size.1.max(1);
    let mut capped_by_raster_budget = false;
    for candidate in [ResolvedScale::X4, ResolvedScale::X2, ResolvedScale::X1] {
        let factor = candidate.factor();
        let Some(rw) = sw.checked_mul(factor) else {
            if candidate != ResolvedScale::X1 {
                capped_by_raster_budget = true;
            }
            continue;
        };
        let Some(rh) = sh.checked_mul(factor) else {
            if candidate != ResolvedScale::X1 {
                capped_by_raster_budget = true;
            }
            continue;
        };
        let fits_viewport = rw <= vw && rh <= vh;
        let pixels = u64::from(rw).saturating_mul(u64::from(rh));
        let fits_budget = pixels <= MAX_PRESENTATION_RASTER_PIXELS;
        if candidate == ResolvedScale::X1 {
            return DisplayFitDecision {
                scale: ResolvedScale::X1,
                predicted_raster: (sw, sh),
                capped_by_raster_budget,
            };
        }
        if fits_viewport {
            if fits_budget {
                return DisplayFitDecision {
                    scale: candidate,
                    predicted_raster: (rw, rh),
                    capped_by_raster_budget,
                };
            }
            capped_by_raster_budget = true;
        }
    }
    DisplayFitDecision {
        scale: ResolvedScale::X1,
        predicted_raster: (sw, sh),
        capped_by_raster_budget,
    }
}

/// Debounced controller for Auto display-fit scale selection.
///
/// Recomputes target scale only on explicit initial activation or after a
/// viewport/source change has remained stable for [`AUTO_SCALE_RESIZE_DEBOUNCE`],
/// never per field and never mid-resize-storm.
#[derive(Debug, Default)]
pub struct AutoScaleController {
    committed: Option<DisplayFitDecision>,
    committed_input: Option<((u32, u32), (u32, u32))>,
    pending_input: Option<((u32, u32), (u32, u32))>,
    pending_since: Option<Instant>,
    recomputations: u64,
}

impl AutoScaleController {
    /// Immediately evaluate and commit display-fit scale (used at window open
    /// or when the player explicitly switches into Auto mode).
    pub fn commit_now(
        &mut self,
        viewport_size: (u32, u32),
        source_size: (u32, u32),
    ) -> DisplayFitDecision {
        let input = (
            (viewport_size.0.max(1), viewport_size.1.max(1)),
            (source_size.0.max(1), source_size.1.max(1)),
        );
        self.pending_input = None;
        self.pending_since = None;
        if self.committed_input == Some(input) {
            if let Some(decision) = self.committed {
                return decision;
            }
        }
        let decision = compute_display_fit(input.0, input.1);
        self.committed_input = Some(input);
        if self.committed.map(|d| d.scale) != Some(decision.scale) {
            self.recomputations += 1;
        }
        self.committed = Some(decision);
        decision
    }

    /// Record a viewport or source size change without immediately changing the
    /// active scale. Repeated resize events restart the debounce timer; moving
    /// back to the already-committed dimensions cancels the pending change.
    pub fn note_viewport_change(
        &mut self,
        viewport_size: (u32, u32),
        source_size: (u32, u32),
        now: Instant,
    ) {
        let input = (
            (viewport_size.0.max(1), viewport_size.1.max(1)),
            (source_size.0.max(1), source_size.1.max(1)),
        );
        if self.committed_input == Some(input) {
            self.pending_input = None;
            self.pending_since = None;
            return;
        }
        if self.pending_input != Some(input) {
            self.pending_input = Some(input);
            self.pending_since = Some(now);
        }
    }

    /// Advance the debounce timer. Returns `Some(decision)` ONLY once a
    /// pending resize has been stable for [`AUTO_SCALE_RESIZE_DEBOUNCE`] AND
    /// produces a different resolved scale (or initial decision).
    pub fn poll(&mut self, now: Instant) -> Option<DisplayFitDecision> {
        let (input, since) = (self.pending_input?, self.pending_since?);
        if now.saturating_duration_since(since) < AUTO_SCALE_RESIZE_DEBOUNCE {
            return None;
        }
        self.pending_input = None;
        self.pending_since = None;
        let decision = compute_display_fit(input.0, input.1);
        self.committed_input = Some(input);
        let scale_changed = self.committed.map(|d| d.scale) != Some(decision.scale);
        self.committed = Some(decision);
        if scale_changed {
            self.recomputations += 1;
            Some(decision)
        } else {
            None
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending_since.map(|since| since + AUTO_SCALE_RESIZE_DEBOUNCE)
    }

    pub fn current(&self) -> Option<DisplayFitDecision> {
        self.committed
    }

    #[cfg(test)]
    pub fn recomputations(&self) -> u64 {
        self.recomputations
    }
}

/// Derive host composition bounds without consulting the VI sample extent.
#[cfg(test)]
pub fn presentation_viewport(surface_size: (u32, u32), shape: FrameShape) -> PresentationViewport {
    fn64_render_wgpu::presentation_viewport(surface_size, shape.presentation())
}

fn replay_viewport(
    target_size: (u32, u32),
    source_size: (u32, u32),
    video: &VideoConfig,
) -> PresentationViewport {
    fn64_render_wgpu::post_process::presentation_viewport_for_crop(
        target_size,
        source_size,
        video.frame_shape().presentation(),
        false,
        video.crop_settings(),
    )
}

/// Derive host composition bounds honoring [`VideoConfig::effective_integer_scale`].
pub fn presentation_viewport_for_video(
    surface_size: (u32, u32),
    source_size: (u32, u32),
    video: &VideoConfig,
) -> PresentationViewport {
    fn64_render_wgpu::post_process::presentation_viewport_for_crop(
        surface_size,
        source_size,
        video.frame_shape().presentation(),
        video.effective_integer_scale(),
        video.crop_settings(),
    )
}

/// [`presentation_viewport_for_video`] inside `area`, or across the whole
/// surface when no drawer boxes the game.
pub fn docked_viewport(
    surface_size: (u32, u32),
    area: Option<fn64_ui::couch::ViewportRect>,
    source_size: (u32, u32),
    video: &VideoConfig,
) -> PresentationViewport {
    let Some(area) = area else {
        return presentation_viewport_for_video(surface_size, source_size, video);
    };
    let mut viewport =
        presentation_viewport_for_video((area.width, area.height), source_size, video);
    viewport.x += area.x;
    viewport.y += area.y;
    viewport
}

pub(crate) trait MotionSurface {
    fn submit_motion(
        &mut self,
        chain: &mut fn64_render_wgpu::PostProcessChain,
        surface_size: (u32, u32),
        source_size: (u32, u32),
        video: &VideoConfig,
    ) -> Result<PresentOutcome, PresentError>;

    fn staged_source(&self) -> (&wgpu::Device, &wgpu::Queue, &wgpu::Texture);
}

impl MotionSurface for Presenter {
    fn submit_motion(
        &mut self,
        chain: &mut fn64_render_wgpu::PostProcessChain,
        surface_size: (u32, u32),
        source_size: (u32, u32),
        video: &VideoConfig,
    ) -> Result<PresentOutcome, PresentError> {
        self.set_hdr_mode(video.effective_hdr().presentation());
        chain.set_surface_format(self.surface_texture_format());
        let area = self.game_area(surface_size, video.frame_shape());
        let viewport = docked_viewport(surface_size, area, source_size, video);
        let config = video.post_process_config();
        let output_encoding = self.output_encoding();
        self.render_motion_subframe_with(|encoder, target, _, _| {
            chain.encode(encoder, target, viewport, config, output_encoding);
        })
    }

    fn staged_source(&self) -> (&wgpu::Device, &wgpu::Queue, &wgpu::Texture) {
        (self.device(), self.queue(), self.texture())
    }
}

pub struct FramePresenter {
    chain: fn64_render_wgpu::PostProcessChain,
    source_size: (u32, u32),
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
            presenter.queue(),
            presenter.texture(),
            presenter.surface_texture_format(),
        )
    }

    pub(crate) fn from_texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        surface_format: wgpu::TextureFormat,
    ) -> Self {
        let size = texture.size();
        Self {
            chain: fn64_render_wgpu::PostProcessChain::new(device, queue, texture, surface_format),
            source_size: (size.width.max(1), size.height.max(1)),
        }
    }

    fn refresh_texture(&mut self, presenter: &Presenter) {
        let size = presenter.texture().size();
        self.source_size = (size.width.max(1), size.height.max(1));
        self.chain.set_source_texture(presenter.texture());
        self.chain
            .set_surface_format(presenter.surface_texture_format());
    }

    pub fn source_size(&self) -> (u32, u32) {
        self.source_size
    }

    #[cfg(test)]
    pub fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        viewport: PresentationViewport,
        filter: DisplayFilter,
    ) {
        self.encode_styled(encoder, target, viewport, filter, AntiAliasing::Off);
    }

    /// Encode with a specific display filter and anti-aliasing setting in SDR.
    #[cfg(test)]
    pub fn encode_styled(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        viewport: PresentationViewport,
        filter: DisplayFilter,
        anti_aliasing: AntiAliasing,
    ) {
        let config = fn64_render_wgpu::PostProcessConfig {
            crop: Default::default(),
            display_filter: filter.presentation(),
            anti_aliasing: anti_aliasing.presentation(),
            vi_deblur: false,
            deband: false,
            crt: fn64_render_wgpu::PresentationCrtMode::Off,
            integer_scale: false,
            hdr: fn64_render_wgpu::PresentationHdrMode::Off,
            remaster_lighting: fn64_render_wgpu::RemasterLightingMode::Off,
        };
        self.encode_chain(
            encoder,
            target,
            viewport,
            config,
            fn64_render_wgpu::PostOutputEncoding::SdrSrgb,
        );
    }

    /// Encode the full composable WGSL post-processing chain into `target`.
    pub fn encode_chain(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        viewport: PresentationViewport,
        config: fn64_render_wgpu::PostProcessConfig,
        output_encoding: fn64_render_wgpu::PostOutputEncoding,
    ) {
        self.chain
            .encode(encoder, target, viewport, config, output_encoding);
    }

    /// Encode the post-processing chain into a linear `Rgba16Float` HDR scene
    /// target and return the cached `Rgba8UnormSrgb` offscreen overlay view
    /// for egui to render into before [`Self::composite_hdr_overlay`].
    pub fn encode_hdr_scene(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        surface_size: (u32, u32),
        viewport: PresentationViewport,
        config: fn64_render_wgpu::PostProcessConfig,
    ) -> wgpu::TextureView {
        self.chain
            .encode_hdr_scene(encoder, surface_size, viewport, config)
    }

    /// Composite the linear HDR scene and sRGB egui overlay into `target`.
    pub fn composite_hdr_overlay(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        output_encoding: fn64_render_wgpu::PostOutputEncoding,
    ) {
        self.chain
            .composite_hdr_overlay(encoder, target, output_encoding);
    }

    pub fn render(
        &mut self,
        presenter: &mut Presenter,
        surface_size: (u32, u32),
        video: &VideoConfig,
    ) -> Result<PresentOutcome, PresentError> {
        presenter.set_hdr_mode(video.effective_hdr().presentation());
        self.refresh_texture(presenter);
        let area = presenter.game_area(surface_size, video.frame_shape());
        let viewport = docked_viewport(surface_size, area, self.source_size, video);
        let config = video.post_process_config();
        let output_encoding = presenter.output_encoding();
        presenter.render_with(|encoder, target, _device, _queue| {
            self.chain
                .encode(encoder, target, viewport, config, output_encoding);
        })
    }

    /// Present one resident 120 Hz motion subframe texture through the exact
    /// same post-processing and swapchain path while leaving the presenter's
    /// ordinary staged fallback texture (`Stage::Keep`) completely untouched.
    pub(crate) fn render_resident_motion(
        &mut self,
        presenter: &mut impl MotionSurface,
        resident: &wgpu::Texture,
        surface_size: (u32, u32),
        video: &VideoConfig,
        replay: Option<&mut crate::instant_replay::Replay>,
    ) -> Result<PresentOutcome, PresentError> {
        let motion_size = (resident.width(), resident.height());
        self.source_size = motion_size;
        self.chain.set_source_texture(resident);
        let outcome = presenter.submit_motion(&mut self.chain, surface_size, motion_size, video);
        let (device, queue, ordinary) = presenter.staged_source();
        if let (Ok(result), Some(replay)) = (&outcome, replay) {
            if result.submitted() {
                replay.capture(device, queue, self, video, Instant::now());
            }
        }
        // Replay must sample the resident subframe before restoring Stage::Keep.
        self.source_size = (ordinary.width(), ordinary.height());
        self.chain.set_source_texture(ordinary);
        outcome
    }

    pub fn prepare(&mut self, presenter: &Presenter) {
        self.refresh_texture(presenter);
    }

    /// Prewarm the active presentation and post-process pipelines for `video`
    /// at session startup so first-frame and first-menu transitions never
    /// stutter on lazy pipeline creation.
    pub fn prewarm(
        &mut self,
        presenter: &mut Presenter,
        surface_size: (u32, u32),
        video: &VideoConfig,
    ) {
        presenter.set_hdr_mode(video.effective_hdr().presentation());
        self.refresh_texture(presenter);
        let mut config = video.post_process_config();
        // If 32-bit color is Auto and HD scale is active, prewarm Deband even
        // before the first HD field raises `staged_render_scale`.
        config.deband |= video.effective_color_32bit_for_geometry();
        self.chain
            .prewarm_pipelines(config, presenter.output_encoding(), surface_size);
    }

    pub fn encode_replay(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::Texture,
        video: &VideoConfig,
    ) {
        self.chain.encode_for_format(
            encoder,
            &target.create_view(&Default::default()),
            target.format(),
            replay_viewport((target.width(), target.height()), self.source_size, video),
            video.post_process_config(),
            fn64_render_wgpu::PostOutputEncoding::SdrSrgb,
        );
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
        // Screenshots always encode 8-bit sRGB PNGs, so render into an
        // offscreen `Rgba8UnormSrgb` target even when the live swapchain uses
        // an HDR format (`Rgba16Float` / `Rgb10a2Unorm`).
        let screenshot_format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let PresentationViewport { width, height, .. } =
            presentation_viewport_for_video(surface_size, self.source_size, video);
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
            format: screenshot_format,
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
        self.chain.encode_for_format(
            &mut encoder,
            &target.create_view(&Default::default()),
            screenshot_format,
            PresentationViewport {
                x: 0,
                y: 0,
                width,
                height,
            },
            video.post_process_config(),
            fn64_render_wgpu::PostOutputEncoding::SdrSrgb,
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
        Ok(GameScreenshot {
            width,
            height,
            rgba,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        presentation_viewport, presentation_viewport_for_video, AntiAliasing, DisplayFilter,
        FrameShape, PresentationViewport, VideoConfig,
    };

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
    fn original_policy_ignores_wide_vi_sample_geometry() {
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

    #[test]
    fn replay_preserves_split_crop_aspect() {
        use fn64_ui::settings::SoloScreenCrop::*;

        let mut video = VideoConfig::default();
        video.set_integer_scale(true);
        for (crop, bounds) in [
            (Split2pTop, (0, 60, 320, 120)),
            (Split2pBottom, (0, 60, 320, 120)),
            (Split2pLeft, (80, 0, 160, 240)),
            (Split2pRight, (80, 0, 160, 240)),
        ] {
            video.set_solo_screen_crop(crop);
            let view = super::replay_viewport((320, 240), (256, 192), &video);
            assert_eq!((view.x, view.y, view.width, view.height), bounds, "{crop:?}");
        }
    }

    #[test]
    fn integer_scale_presentation_viewport_honors_video_config() {
        let mut video = VideoConfig::default();
        assert_eq!(
            presentation_viewport_for_video((1920, 1080), (320, 240), &video),
            PresentationViewport {
                x: 240,
                y: 0,
                width: 1440,
                height: 1080,
            }
        );
        video.set_integer_scale(true);
        assert_eq!(
            presentation_viewport_for_video((1920, 1080), (320, 240), &video),
            PresentationViewport {
                x: 320,
                y: 60,
                width: 1280,
                height: 960,
            }
        );
    }

    #[test]
    fn display_fit_selects_highest_legal_scale_fitting_viewport_and_raster_cap() {
        use super::{
            compute_display_fit, predicted_raster_size, DisplayFitDecision, ResolvedScale,
            MAX_PRESENTATION_RASTER_PIXELS,
        };
        assert_eq!(MAX_PRESENTATION_RASTER_PIXELS, 8_388_608);

        // Standard 320x240 source across 1x, 2x, 3x (720p), 4x (1080p), and 4K viewports.
        assert_eq!(
            compute_display_fit((480, 360), (320, 240)),
            DisplayFitDecision {
                scale: ResolvedScale::X1,
                predicted_raster: (320, 240),
                capped_by_raster_budget: false,
            }
        );
        assert_eq!(
            compute_display_fit((640, 480), (320, 240)),
            DisplayFitDecision {
                scale: ResolvedScale::X2,
                predicted_raster: (640, 480),
                capped_by_raster_budget: false,
            }
        );
        assert_eq!(
            compute_display_fit((960, 720), (320, 240)),
            DisplayFitDecision {
                scale: ResolvedScale::X2,
                predicted_raster: (640, 480),
                capped_by_raster_budget: false,
            }
        );
        assert_eq!(
            compute_display_fit((1440, 1080), (320, 240)),
            DisplayFitDecision {
                scale: ResolvedScale::X4,
                predicted_raster: (1280, 960),
                capped_by_raster_budget: false,
            }
        );
        // Hi-res 640x480 source: 2x fits 1080p, 4x (4.9M px <= 8.39M px) fits 4K.
        assert_eq!(
            compute_display_fit((1440, 1080), (640, 480)).scale,
            ResolvedScale::X2
        );
        assert_eq!(
            compute_display_fit((2880, 2160), (640, 480)),
            DisplayFitDecision {
                scale: ResolvedScale::X4,
                predicted_raster: (2560, 1920),
                capped_by_raster_budget: false,
            }
        );

        // 4x over-budget cap fallback: 1024x520 at 4x is 4096x2080 = 8,519,680 > 8,388,608.
        // Even on a huge viewport, Auto must fall back to 2x (2048x1040) and flag the cap.
        assert_eq!(
            compute_display_fit((5000, 3000), (1024, 520)),
            DisplayFitDecision {
                scale: ResolvedScale::X2,
                predicted_raster: (2048, 1040),
                capped_by_raster_budget: true,
            }
        );
        // 2x also over budget: 2048x1200 at 2x is 4096x2400 = 9,830,400 > 8,388,608 -> 1x.
        assert_eq!(
            compute_display_fit((5000, 3000), (2048, 1200)),
            DisplayFitDecision {
                scale: ResolvedScale::X1,
                predicted_raster: (2048, 1200),
                capped_by_raster_budget: true,
            }
        );
        assert_eq!(predicted_raster_size((320, 240), ResolvedScale::X4), (1280, 960));
    }

    #[test]
    fn auto_scale_resize_storm_debounces_and_never_triggers_repeated_resets() {
        use super::{AutoScaleController, ResolvedScale, AUTO_SCALE_RESIZE_DEBOUNCE};
        use std::time::{Duration, Instant};

        let mut controller = AutoScaleController::default();
        let t0 = Instant::now();
        let initial = controller.commit_now((960, 720), (320, 240));
        assert_eq!(initial.scale, ResolvedScale::X2);
        assert_eq!(controller.recomputations(), 1);

        // Simulate 100 rapid resize events across 1x/2x/4x boundaries every 15 ms (1.5 s storm).
        let mut now = t0;
        for step in 1..=100u32 {
            now += Duration::from_millis(15);
            let width = match step % 3 {
                0 => 480,
                1 => 960,
                _ => 1600,
            };
            let height = width * 3 / 4;
            controller.note_viewport_change((width, height), (320, 240), now);
            assert_eq!(
                controller.poll(now),
                None,
                "resize storm step {step} must never commit mid-storm"
            );
        }
        assert_eq!(
            controller.recomputations(),
            1,
            "entire resize storm must cause zero scale resets"
        );

        // Final settled viewport at 1440x1080 (4x). Just before debounce expires: still no change.
        now += Duration::from_millis(15);
        controller.note_viewport_change((1440, 1080), (320, 240), now);
        assert_eq!(
            controller.poll(now + AUTO_SCALE_RESIZE_DEBOUNCE - Duration::from_millis(1)),
            None
        );
        // Once stable for the full debounce window: commits exactly once to 4x.
        let settled = controller
            .poll(now + AUTO_SCALE_RESIZE_DEBOUNCE)
            .expect("stable resize should commit");
        assert_eq!(settled.scale, ResolvedScale::X4);
        assert_eq!(settled.predicted_raster, (1280, 960));
        assert_eq!(controller.recomputations(), 2);

        // Subsequent resize that lands in the SAME 4x bucket triggers zero scale reset.
        let t_same = now + Duration::from_secs(2);
        controller.note_viewport_change((1600, 1200), (320, 240), t_same);
        assert_eq!(controller.poll(t_same + AUTO_SCALE_RESIZE_DEBOUNCE), None);
        assert_eq!(controller.recomputations(), 2);

        // Per-field calls with unchanged viewport/source do zero work and never reset.
        for i in 1..=200u64 {
            let t = t_same + Duration::from_secs(3) + Duration::from_millis(i * 16);
            controller.note_viewport_change((1600, 1200), (320, 240), t);
            assert_eq!(controller.poll(t), None);
            assert_eq!(controller.next_deadline(), None);
        }
        assert_eq!(controller.recomputations(), 2);
    }

    #[test]
    fn logical_guest_source_size_recovers_guest_extent_from_post_vi_scanout() {
        use super::{
            compute_display_fit, logical_guest_source_size, AutoScaleController, ResolvedScale,
            AUTO_SCALE_RESIZE_DEBOUNCE,
        };
        use fn64_render::{
            PresentedPostViField, ViPresentation, ViScanoutRegisters, ViScanoutState,
        };
        use std::time::Instant;

        let make_field = |out_w: u32,
                          out_h: u32,
                          vi_width: u32,
                          x_scale: u32,
                          y_scale: u32,
                          interlaced: bool| {
            let mut words = [0u32; ViScanoutRegisters::WORD_COUNT];
            words[0] = 2 | if interlaced { 1 << 6 } else { 0 };
            words[2] = vi_width;
            words[9] = out_w;
            words[10] = out_h * 2;
            words[12] = x_scale;
            words[13] = y_scale;
            let presentation = ViPresentation {
                scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
                ..Default::default()
            };
            PresentedPostViField::rgba8888(
                presentation,
                out_w,
                out_h,
                vec![0u8; (out_w * out_h * 4) as usize],
            )
            .unwrap()
        };

        // Standard 320x240 progressive scanned out to 640x237 (x_scale=0x200, y_scale=0x400).
        let std_field = make_field(640, 237, 320, 0x200, 0x400, false);
        assert_eq!(logical_guest_source_size(&std_field), (320, 237));
        assert_eq!(
            compute_display_fit((1920, 1440), logical_guest_source_size(&std_field)).scale,
            ResolvedScale::X4
        );
        assert_eq!(
            compute_display_fit((1440, 1080), logical_guest_source_size(&std_field)).scale,
            ResolvedScale::X4
        );
        assert_eq!(
            compute_display_fit((960, 720), logical_guest_source_size(&std_field)).scale,
            ResolvedScale::X2
        );

        // 440x330 progressive scanned out to 640x237 (x_scale=0x2c0, y_scale=0x580).
        let wide_guest_field = make_field(640, 237, 440, 0x2c0, 0x580, false);
        assert_eq!(logical_guest_source_size(&wide_guest_field), (440, 326));
        assert_eq!(
            compute_display_fit((1920, 1440), logical_guest_source_size(&wide_guest_field)).scale,
            ResolvedScale::X4
        );
        assert_eq!(
            compute_display_fit((1440, 1080), logical_guest_source_size(&wide_guest_field)).scale,
            ResolvedScale::X2
        );

        // Genuine hi-res 640x480i interlaced doubled-stride (vi_width=1280, x_scale=0x400),
        // including cropped active widths like 639 active columns against 1280-pixel stride.
        let hires_field = make_field(640, 237, 1280, 0x400, 0x400, true);
        assert_eq!(logical_guest_source_size(&hires_field), (640, 474));
        let cropped_hires_field = make_field(639, 237, 1280, 0x400, 0x400, true);
        assert_eq!(logical_guest_source_size(&cropped_hires_field), (639, 474));
        assert_eq!(
            compute_display_fit((1920, 1440), logical_guest_source_size(&hires_field)).scale,
            ResolvedScale::X2
        );
        assert_eq!(
            compute_display_fit((2880, 2160), logical_guest_source_size(&hires_field)).scale,
            ResolvedScale::X4
        );

        // AutoScaleController on a 2560x1440 (1920x1440 4:3) display opens at 4x
        // and must stay locked at 4x after post-VI fields arrive (zero 4x -> 2x drop).
        let mut controller = AutoScaleController::default();
        let t0 = Instant::now();
        let initial = controller.commit_now((1920, 1440), (320, 240));
        assert_eq!(initial.scale, ResolvedScale::X4);
        assert_eq!(controller.recomputations(), 1);

        controller.note_viewport_change((1920, 1440), logical_guest_source_size(&std_field), t0);
        assert_eq!(controller.poll(t0 + AUTO_SCALE_RESIZE_DEBOUNCE), None);
        assert_eq!(controller.current().unwrap().scale, ResolvedScale::X4);

        let t1 = t0 + AUTO_SCALE_RESIZE_DEBOUNCE * 2;
        controller.note_viewport_change(
            (1920, 1440),
            logical_guest_source_size(&wide_guest_field),
            t1,
        );
        assert_eq!(controller.poll(t1 + AUTO_SCALE_RESIZE_DEBOUNCE), None);
        assert_eq!(controller.current().unwrap().scale, ResolvedScale::X4);
        assert_eq!(controller.recomputations(), 1);
    }

    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn display_filter_samples_the_same_two_texels_on_gpu() {
        use crate::present::pollster_block_on;
        use std::time::Duration;
        use DisplayFilter::{Sharp, Smooth};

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
        let mut renderer =
            super::FramePresenter::from_texture(&device, &queue, &source, surface_format);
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
        for row in 0..3 {
            for pixel in data[row * 256..row * 256 + 16].chunks_exact(4) {
                assert_eq!([pixel[0], pixel[1], pixel[3]], [178, 144, 255]);
            }
        }
        assert_eq!(reds(0), [0, 0, 255, 255]);
        assert_eq!(reds(2), reds(0));
        let [black, quarter, three_quarters, white] = reds(1);
        assert_eq!([black, white], [0, 255]);
        assert!(
            (135..=139).contains(&quarter) && (223..=227).contains(&three_quarters),
            "{:?}",
            reds(1)
        );
    }

    fn render_field_styled(
        source: (u32, u32, &[u8]),
        target: (u32, u32),
        filter: DisplayFilter,
        anti_aliasing: AntiAliasing,
    ) -> Vec<u8> {
        use crate::present::pollster_block_on;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster_block_on(instance.request_adapter(&Default::default()))
            .expect("host graphics adapter");
        let (device, queue) = pollster_block_on(adapter.request_device(&Default::default()))
            .expect("host graphics device");
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let texture = |(width, height), usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width,
                    height,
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
        let (sw, sh, rgba) = source;
        let field = texture(
            (sw, sh),
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        queue.write_texture(
            field.as_image_copy(),
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(sw * 4),
                rows_per_image: Some(sh),
            },
            field.size(),
        );
        let output = texture(
            target,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let mut renderer = super::FramePresenter::from_texture(&device, &queue, &field, format);
        let pitch = (target.0 * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(pitch) * u64::from(target.1),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        renderer.encode_styled(
            &mut encoder,
            &output.create_view(&Default::default()),
            presentation_viewport(target, FrameShape::Stretch),
            filter,
            anti_aliasing,
        );
        encoder.copy_texture_to_buffer(
            output.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(target.1),
                },
            },
            output.size(),
        );
        queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
        let timeout = std::time::Duration::from_secs(10);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let data = readback.slice(..).get_mapped_range().unwrap();
        data.chunks_exact(pitch as usize)
            .flat_map(|row| row[..target.0 as usize * 4].to_vec())
            .collect()
    }

    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn fxaa_smooths_a_diagonal_staircase_and_leaves_flat_color_unchanged() {
        use AntiAliasing::{Fxaa, Off};
        use DisplayFilter::Sharp;
        const SIZE: u32 = 32;
        let inside = |x: u32, y: u32| 3 * y < x + 16;
        let staircase: Vec<u8> = (0..SIZE * SIZE)
            .flat_map(|i| {
                if inside(i % SIZE, i / SIZE) {
                    [230, 230, 230, 255]
                } else {
                    [20, 20, 20, 255]
                }
            })
            .collect();
        let field = (SIZE, SIZE, staircase.as_slice());
        let plain = render_field_styled(field, (SIZE, SIZE), Sharp, Off);
        assert_eq!(plain, staircase, "1:1 Sharp presentation copies the field");
        let smoothed = render_field_styled(field, (SIZE, SIZE), Sharp, Fxaa);
        let mut blended = 0;
        for y in 0..SIZE {
            for x in 0..SIZE {
                let i = ((y * SIZE + x) * 4) as usize;
                let pixel = &smoothed[i..i + 4];
                assert_eq!(pixel[3], 255);
                if pixel != &staircase[i..i + 4] {
                    let near = (0..SIZE).any(|x2| {
                        (x2 as i32 - x as i32).abs() <= 1
                            && [y.saturating_sub(1), y, (y + 1).min(SIZE - 1)]
                                .iter()
                                .any(|&y2| inside(x2, y2) != inside(x, y))
                    });
                    assert!(near, "({x}, {y}) changed away from the edge: {pixel:?}");
                    if (40..=210).contains(&pixel[0]) {
                        blended += 1;
                    }
                }
            }
        }
        assert!(blended >= 24, "only {blended} edge pixels blended");

        let flat: Vec<u8> = [32, 144, 178, 255].repeat((SIZE * SIZE) as usize);
        let field = (SIZE, SIZE, flat.as_slice());
        assert_eq!(render_field_styled(field, (SIZE, SIZE), Sharp, Fxaa), flat);
    }

    /// Manual sample export through the real presentation path: each
    /// `in.ppm:out.ppm` pair in `FN64_FXAA_SAMPLES` (comma separated) is
    /// presented 1:1 with FXAA. Without the variable this test does nothing.
    #[test]
    #[ignore = "manual: requires a host graphics adapter and FN64_FXAA_SAMPLES"]
    fn fxaa_export_samples() {
        use AntiAliasing::Fxaa;
        use DisplayFilter::Sharp;
        let Some(pairs) = std::env::var_os("FN64_FXAA_SAMPLES") else {
            eprintln!("FN64_FXAA_SAMPLES unset; nothing exported");
            return;
        };
        for pair in pairs.to_str().expect("UTF-8 sample paths").split(',') {
            let (input, output) = pair.split_once(':').expect("in.ppm:out.ppm");
            let data = std::fs::read(input).expect("read sample PPM");
            let header: Vec<&[u8]> = data.splitn(5, |b| b.is_ascii_whitespace()).collect();
            assert_eq!(header[0], b"P6", "{input} is not a binary PPM");
            let number =
                |field: &[u8]| -> u32 { std::str::from_utf8(field).unwrap().parse().unwrap() };
            let (width, height) = (number(header[1]), number(header[2]));
            let rgb = &data[data.len() - (width * height * 3) as usize..];
            let rgba: Vec<u8> = rgb
                .chunks_exact(3)
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect();
            let started = std::time::Instant::now();
            let out = render_field_styled((width, height, &rgba), (width, height), Sharp, Fxaa);
            eprintln!(
                "{input} -> {output}: {width}x{height} in {:?}",
                started.elapsed()
            );
            let mut file = format!("P6\n{width} {height}\n255\n").into_bytes();
            file.extend(out.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]));
            std::fs::write(output, file).expect("write FXAA sample");
        }
    }

    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn minified_axes_box_filter_one_texel_patterns_in_linear_light() {
        use AntiAliasing::Off;
        use DisplayFilter::{Sharp, Smooth};
        let pixel = |on: bool| {
            if on {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 255]
            }
        };
        let checker: Vec<u8> = (0..64)
            .flat_map(|i| pixel((i % 8 + i / 8) % 2 == 1))
            .collect();
        let stripes: Vec<u8> = (0..8).flat_map(|i| pixel(i % 2 == 1)).collect();
        let near = |value: u8, expected: f32| (f32::from(value) - expected).abs() <= 2.0;
        for filter in [Sharp, Smooth] {
            let gray = render_field_styled((8, 8, &checker), (2, 2), filter, Off);
            for pixel in gray.chunks_exact(4) {
                assert!(
                    pixel[..3].iter().all(|&v| near(v, 187.5)),
                    "{filter:?} {gray:?}"
                );
                assert_eq!(pixel[3], 255);
            }
            let thirds = render_field_styled((8, 1, &stripes), (3, 2), filter, Off);
            for row in thirds.chunks_exact(12) {
                for (pixel, expected) in row.chunks_exact(4).zip([164.8, 187.5, 207.2]) {
                    assert!(
                        pixel[..3].iter().all(|&v| near(v, expected)),
                        "{filter:?} {thirds:?}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn screenshot_reads_the_game_viewport_at_both_camera_aspects_and_hdr_surface() {
        use crate::present::pollster_block_on;
        use crate::video_config::CameraAspect;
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
            wgpu::TextureFormat::Rgba16Float,
        ] {
            let mut renderer =
                super::FramePresenter::from_texture(&device, &queue, &source, format);
            for (camera, width) in [(CameraAspect::Original, 24), (CameraAspect::Widescreen, 32)] {
                let mut video = VideoConfig {
                    field_camera: camera,
                    anti_aliasing: AntiAliasing::Off,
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
    fn ultrawide_frame_shape_fits_21_by_9_on_wider_and_narrower_surfaces() {
        assert_eq!(
            presentation_viewport((2520, 1080), FrameShape::Ultrawide),
            PresentationViewport {
                x: 0,
                y: 0,
                width: 2520,
                height: 1080,
            }
        );
        assert_eq!(
            presentation_viewport((1920, 1080), FrameShape::Ultrawide),
            PresentationViewport {
                x: 0,
                y: 129,
                width: 1920,
                height: 822,
            }
        );
    }
}

//! Optional host raster belonging to a specific native VI field.

use crate::RenderError;
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PresentationGeometryUnavailable {
    NotRequested,
    #[default]
    AwaitingPublishedTarget,
    UnsupportedTask,
    UnsupportedScanout,
    GuestFramebufferChanged,
    GpuRenderFailed,
    SettingChanged,
    Pending,
    Superseded,
    WorkerUnavailable,
    TimedOut,
}

impl PresentationGeometryUnavailable {
    /// Short machine- and UI-friendly identifier for side-panel / HUD reporting.
    pub const fn label(self) -> &'static str {
        match self {
            Self::NotRequested => "not-requested",
            Self::AwaitingPublishedTarget => "awaiting-target",
            Self::UnsupportedTask => "unsupported-task",
            Self::UnsupportedScanout => "unsupported-scanout",
            Self::GuestFramebufferChanged => "guest-fb-changed",
            Self::GpuRenderFailed => "gpu-render-failed",
            Self::SettingChanged => "setting-changed",
            Self::Pending => "pending",
            Self::Superseded => "superseded",
            Self::WorkerUnavailable => "worker-unavailable",
            Self::TimedOut => "timed-out",
        }
    }

    /// Human-readable explanation of why upscaled presentation fell back to 1x.
    pub const fn description(self) -> &'static str {
        match self {
            Self::NotRequested => "Native 1x resolution selected",
            Self::AwaitingPublishedTarget => "Waiting for first RDP framebuffer publish",
            Self::UnsupportedTask => "RDP packet contains unsupported draw or depth state",
            Self::UnsupportedScanout => "VI scanout mode or extents cannot be mapped",
            Self::GuestFramebufferChanged => "Guest CPU overwrote the framebuffer in RDRAM",
            Self::GpuRenderFailed => "Host GPU upscaled rasterization failed",
            Self::SettingChanged => "Video presentation setting changed mid-frame",
            Self::Pending => "Upscaled presentation raster is in flight",
            Self::Superseded => "Superseded by a newer VI field before completion",
            Self::WorkerUnavailable => "Presentation geometry worker is unavailable",
            Self::TimedOut => "Upscaled worker missed the VI presentation deadline",
        }
    }
}

impl std::fmt::Display for PresentationGeometryUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// A composed image that lives in a renderer's device memory.
///
/// A presenter that shares the renderer's device downcasts through
/// [`Self::as_any`] and samples the image in place; any other consumer reads
/// it back through [`PresentationGeometry::rgba8`].
pub trait ResidentPresentationImage: std::any::Any + Send + Sync + std::fmt::Debug {
    /// Read the complete tightly packed RGBA8888 image into host memory.
    fn read_rgba8(&self) -> Result<Vec<u8>, RenderError>;
    fn as_any(&self) -> &dyn std::any::Any;
}

pub struct PresentationGeometry {
    origin: u32,
    scale: u32,
    width: u32,
    height: u32,
    rgba8: OnceLock<Vec<u8>>,
    resident: Option<Arc<dyn ResidentPresentationImage>>,
}

fn validate(scale: u32, width: u32, height: u32) -> Result<usize, RenderError> {
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4));
    match bytes {
        Some(bytes) if matches!(scale, 2 | 4 | 8) && width != 0 && height != 0 => Ok(bytes),
        _ => Err(RenderError::Backend {
            backend: "presentation-geometry",
            reason: "invalid density, extents or RGBA byte count".into(),
        }),
    }
}

impl PresentationGeometry {
    pub fn rgba8888(
        origin: u32,
        scale: u32,
        width: u32,
        height: u32,
        rgba8: Vec<u8>,
    ) -> Result<Self, RenderError> {
        if validate(scale, width, height)? != rgba8.len() {
            return Err(RenderError::Backend {
                backend: "presentation-geometry",
                reason: "invalid density, extents or RGBA byte count".into(),
            });
        }
        Ok(Self {
            origin,
            scale,
            width,
            height,
            rgba8: OnceLock::from(rgba8),
            resident: None,
        })
    }

    /// Bind a device-resident image; host bytes are read back only on first request.
    pub fn resident(
        origin: u32,
        scale: u32,
        width: u32,
        height: u32,
        image: Arc<dyn ResidentPresentationImage>,
    ) -> Result<Self, RenderError> {
        validate(scale, width, height)?;
        Ok(Self {
            origin,
            scale,
            width,
            height,
            rgba8: OnceLock::new(),
            resident: Some(image),
        })
    }

    pub const fn origin(&self) -> u32 {
        self.origin
    }
    pub const fn scale(&self) -> u32 {
        self.scale
    }
    pub const fn width(&self) -> u32 {
        self.width
    }
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// The device image, when this geometry was composed in device memory.
    pub fn resident_image(&self) -> Option<&Arc<dyn ResidentPresentationImage>> {
        self.resident.as_ref()
    }

    /// Host RGBA8888 bytes, reading a resident image back once on first use.
    pub fn try_rgba8(&self) -> Result<&[u8], RenderError> {
        if let Some(bytes) = self.rgba8.get() {
            return Ok(bytes);
        }
        let image = self
            .resident
            .as_ref()
            .expect("geometry without host bytes is resident");
        let bytes = image.read_rgba8()?;
        let expected = self.width as usize * self.height as usize * 4;
        if bytes.len() != expected {
            return Err(RenderError::Backend {
                backend: "presentation-geometry",
                reason: format!(
                    "resident readback returned {} bytes for {}x{} RGBA",
                    bytes.len(),
                    self.width,
                    self.height
                ),
            });
        }
        Ok(self.rgba8.get_or_init(|| bytes))
    }

    /// # Panics
    /// If a resident image cannot be read back.
    pub fn rgba8(&self) -> &[u8] {
        self.try_rgba8()
            .unwrap_or_else(|error| panic!("presentation geometry readback failed: {error}"))
    }
}

impl std::fmt::Debug for PresentationGeometry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresentationGeometry")
            .field("origin", &self.origin)
            .field("scale", &self.scale)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("host_bytes", &self.rgba8.get().map(Vec::len))
            .field("resident", &self.resident)
            .finish()
    }
}

/// Equal images have equal metadata and equal pixels; comparing reads a
/// resident image back.
impl PartialEq for PresentationGeometry {
    fn eq(&self, other: &Self) -> bool {
        (self.origin, self.scale, self.width, self.height)
            == (other.origin, other.scale, other.width, other.height)
            && self.rgba8() == other.rgba8()
    }
}

impl Eq for PresentationGeometry {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct Device(Vec<u8>, AtomicUsize);

    impl ResidentPresentationImage for Device {
        fn read_rgba8(&self) -> Result<Vec<u8>, RenderError> {
            self.1.fetch_add(1, Ordering::Relaxed);
            Ok(self.0.clone())
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[test]
    fn a_resident_image_reads_back_once_and_only_at_its_exact_extent() {
        let device = Arc::new(Device(vec![7; 2 * 2 * 4], AtomicUsize::new(0)));
        let image = PresentationGeometry::resident(0, 2, 2, 2, device.clone()).unwrap();
        assert_eq!(device.1.load(Ordering::Relaxed), 0);
        assert_eq!(image.rgba8(), [7; 16]);
        assert_eq!(image.rgba8(), [7; 16]);
        assert_eq!(device.1.load(Ordering::Relaxed), 1);
        assert!(image
            .resident_image()
            .unwrap()
            .as_any()
            .downcast_ref::<Device>()
            .is_some());

        let short = Arc::new(Device(vec![7; 15], AtomicUsize::new(0)));
        let image = PresentationGeometry::resident(0, 2, 2, 2, short).unwrap();
        assert!(image.try_rgba8().is_err());
        assert!(PresentationGeometry::resident(0, 3, 2, 2, device).is_err());
    }
}

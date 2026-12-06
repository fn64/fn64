//! Optional host raster belonging to a specific native VI field.

use crate::RenderError;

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

#[derive(Debug, PartialEq, Eq)]
pub struct PresentationGeometry {
    origin: u32,
    scale: u32,
    width: u32,
    height: u32,
    rgba8: Vec<u8>,
}

impl PresentationGeometry {
    pub fn rgba8888(
        origin: u32,
        scale: u32,
        width: u32,
        height: u32,
        rgba8: Vec<u8>,
    ) -> Result<Self, RenderError> {
        if !matches!(scale, 2 | 4)
            || width == 0
            || height == 0
            || (width as usize)
                .checked_mul(height as usize)
                .and_then(|n| n.checked_mul(4))
                != Some(rgba8.len())
        {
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
            rgba8,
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
    pub fn rgba8(&self) -> &[u8] {
        &self.rgba8
    }
}

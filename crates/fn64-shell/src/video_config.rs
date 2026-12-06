//! Player-facing video/display settings, persisted to TOML at
//! `~/.config/fn64/video.toml` (platform equivalent via `dirs`), edited live
//! from the settings overlay's Video tab. Mirrors [`crate::input_map::InputConfig`]'s
//! load/save/persist pattern.
//!
//! ## Why overscan is a setting, not a derived crop
//!
//! WM2000 fills framebuffer columns 0..478 of a 480-wide line while the VI
//! scans out all 480, so the uncovered rightmost column presents stale RDRAM.
//! A real N64 hides that column behind the TV's overscan; fn64 shows the whole
//! scanned rectangle. Which columns are "overscan" is a *display policy*, not
//! something any RDP/VI oracle can adjudicate (the column IS genuinely
//! scanned) -- so it's a player setting with a default that hides the artifact,
//! not a geometry-derived crop. `overscan=0` presents the raw full scanout.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CameraAspect {
    #[default]
    Original,
    Widescreen,
}

impl CameraAspect {
    pub fn window_size(self, height: u32, available_width: u32) -> (u32, u32) {
        let (n, d) = match self {
            Self::Original => (4u64, 3u64),
            Self::Widescreen => (16, 9),
        };
        let width = (u64::from(height.max(1)) * n + d / 2) / d;
        if width <= u64::from(available_width.max(1)) {
            (width as u32, height.max(1))
        } else {
            let width = available_width.max(1);
            (width, ((u64::from(width) * d + n / 2) / n).max(1) as u32)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameShape {
    Original,
    Widescreen,
    Stretch,
}

/// The default right-edge crop: exactly the one uncovered overscan column on
/// the standard 480-active NTSC framebuffer (WM2000's col 479). Small enough
/// to never eat real content, enough to hide the stale column.
const DEFAULT_OVERSCAN: u32 = 1;

/// Sampling used when the final VI field is resized to the window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayFilter {
    #[default]
    Sharp,
    Smooth,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum RenderResolution {
    #[default]
    #[serde(rename = "1x")]
    #[value(name = "1x")]
    Native,
    #[serde(rename = "2x")]
    #[value(name = "2x")]
    Double,
    #[serde(rename = "4x")]
    #[value(name = "4x")]
    Quadruple,
}

impl RenderResolution {
    pub fn factor(self) -> u32 {
        match self {
            Self::Native => 1,
            Self::Double => 2,
            Self::Quadruple => 4,
        }
    }
}

// `OVERSCAN_ENV` (the `FN64_OVERSCAN` name and its `std::env::var` read) lived
// here. The name still works, but `cli.rs` owns it now: `--overscan <px>`,
// `[video] overscan` in `fn64.toml`, and the variable all resolve there, and
// `load` receives the winner. That keeps this module free of the process
// environment and puts the precedence in one place.

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoConfig {
    /// Columns cropped from the right edge on present. `0` = full raw scanout
    /// (the stale overscan column shows); `N` = crop N columns so the
    /// uncovered overscan isn't displayed. Display-time only: guest RDRAM and
    /// the framebuffer stride are untouched, kept columns stay byte-identical.
    pub overscan: u32,
    /// When true, stretch the game to fill the whole window (no letterbox
    /// matte), sacrificing the original display aspect. When false (default),
    /// the game is centered at the N64's original 4:3 aspect with a matte.
    pub zoom_fill: bool,
    pub display_filter: DisplayFilter,
    pub hud: bool,
    #[serde(skip)]
    pub hud_override: Option<bool>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub game_cameras: BTreeMap<String, CameraAspect>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub game_resolutions: BTreeMap<String, RenderResolution>,
    #[serde(skip)]
    pub geometry_control: Option<fn64_render_wgpu::PresentationGeometryControl>,
    #[serde(skip)]
    pub resolution_override: Option<RenderResolution>,
    #[serde(skip)]
    pub field_camera: CameraAspect,
    /// When false, [`VideoConfig::save`] is a no-op -- a property of this
    /// in-memory copy (e.g. the `--demo` throwaway), not of the user's file.
    #[serde(skip, default = "persist_default")]
    pub persist: bool,
}

fn persist_default() -> bool {
    true
}

impl Default for VideoConfig {
    fn default() -> Self {
        VideoConfig {
            overscan: DEFAULT_OVERSCAN,
            zoom_fill: false,
            display_filter: DisplayFilter::Sharp,
            hud: false,
            hud_override: None,
            game_cameras: BTreeMap::new(),
            game_resolutions: BTreeMap::new(),
            geometry_control: None,
            resolution_override: None,
            field_camera: CameraAspect::Original,
            persist: true,
        }
    }
}

impl VideoConfig {
    pub fn hud_visible(&self) -> bool {
        self.hud_override.unwrap_or(self.hud)
    }

    pub fn set_hud(&mut self, visible: bool) {
        self.hud_override = None;
        self.hud = visible;
    }

    pub fn game_resolution(&self) -> RenderResolution {
        self.resolution_override
            .or_else(|| {
                crate::widescreen::profile_id()
                    .and_then(|id| self.game_resolutions.get(id).copied())
            })
            .unwrap_or_default()
    }

    pub fn set_game_resolution(&mut self, id: &str, resolution: RenderResolution) {
        self.resolution_override = None;
        self.game_resolutions.insert(id.into(), resolution);
        self.apply_resolution();
    }

    pub fn apply_resolution(&self) {
        if let Some(control) = &self.geometry_control {
            use fn64_render_wgpu::PresentationGeometryScale;
            control.set_scale(match self.game_resolution() {
                RenderResolution::Native => None,
                RenderResolution::Double => Some(PresentationGeometryScale::X2),
                RenderResolution::Quadruple => Some(PresentationGeometryScale::X4),
            });
        }
    }

    pub fn frame_shape(&self) -> FrameShape {
        if self.field_camera == CameraAspect::Widescreen {
            FrameShape::Widescreen
        } else if self.zoom_fill && crate::widescreen::profile_id().is_none() {
            FrameShape::Stretch
        } else {
            FrameShape::Original
        }
    }

    /// `~/.config/fn64/video.toml` (platform equivalent via `dirs`).
    pub fn path() -> Option<std::path::PathBuf> {
        Some(dirs::config_dir()?.join("fn64").join("video.toml"))
    }

    /// Load the saved config, then apply `overscan_override` if the resolved
    /// configuration supplied one. Never fatal: a missing file is first-run,
    /// and a malformed one is logged and replaced by defaults in memory.
    pub fn load(overscan_override: Option<u32>) -> Self {
        let mut config = Self::path()
            .and_then(|path| std::fs::read_to_string(&path).ok().map(|t| (path, t)))
            .map(|(path, text)| match toml::from_str::<VideoConfig>(&text) {
                Ok(config) => {
                    println!("[fn64-shell] video config loaded from {}", path.display());
                    config
                }
                Err(e) => {
                    eprintln!(
                        "[fn64-shell] video config {} is malformed ({e}) -- using defaults",
                        path.display()
                    );
                    Self::default()
                }
            })
            .unwrap_or_default();
        // The resolved override wins for this session (gates/captures force a
        // value) but is not persisted back.
        if let Some(px) = overscan_override {
            println!("[fn64-shell] overscan={px} overrides the saved value for this session");
            config.overscan = px;
        }
        config
    }

    /// Persist to disk. Failures are logged, never fatal.
    pub fn save(&self) {
        if !self.persist {
            return;
        }
        let Some(path) = Self::path() else {
            eprintln!(
                "[fn64-shell] no config directory on this platform -- video config not saved"
            );
            return;
        };
        let text = toml::to_string_pretty(self).expect("VideoConfig serializes to TOML");
        let result = std::fs::create_dir_all(path.parent().expect("config path has a parent"))
            .and_then(|()| std::fs::write(&path, text));
        if let Err(e) = result {
            eprintln!(
                "[fn64-shell] failed to save video config {}: {e}",
                path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_camera_preserves_window_height_unless_the_display_limits_width() {
        let wide = CameraAspect::Widescreen.window_size(960, 2560);
        assert_eq!(wide, (1707, 960));
        assert_eq!(
            CameraAspect::Original.window_size(wide.1, 2560),
            (1280, 960)
        );
        assert_eq!(CameraAspect::Widescreen.window_size(960, 1280), (1280, 720));
    }

    #[test]
    fn default_crops_exactly_the_one_overscan_column() {
        assert_eq!(VideoConfig::default().overscan, 1);
        assert!(!VideoConfig::default().zoom_fill);
    }

    #[test]
    fn roundtrips_through_toml() {
        let c = VideoConfig {
            overscan: 4,
            zoom_fill: true,
            display_filter: DisplayFilter::Smooth,
            hud: true,
            hud_override: Some(false),
            field_camera: CameraAspect::Original,
            game_cameras: BTreeMap::from([("test-game".into(), CameraAspect::Widescreen)]),
            game_resolutions: BTreeMap::from([("test-game".into(), RenderResolution::Double)]),
            geometry_control: None,
            resolution_override: None,
            persist: true,
        };
        let text = toml::to_string_pretty(&c).expect("serializes");
        let back: VideoConfig = toml::from_str(&text).expect("deserializes");
        assert!(!c.hud_visible());
        assert!(back.hud_visible());
        assert_eq!(back.overscan, 4);
        assert!(back.zoom_fill);
        assert_eq!(back.display_filter, DisplayFilter::Smooth);
        assert_eq!(back.game_cameras, c.game_cameras);
        assert_eq!(back.game_resolutions, c.game_resolutions);
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let back: VideoConfig = toml::from_str("overscan = 2\n").expect("deserializes");
        assert!(!back.hud_visible());
        assert_eq!(back.overscan, 2);
        assert!(!back.zoom_fill); // #[serde(default)] filled it
        assert_eq!(back.display_filter, DisplayFilter::Sharp);
    }
}

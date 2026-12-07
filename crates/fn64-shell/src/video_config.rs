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
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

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
    #[serde(rename = "4x", alias = "8x")]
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

/// How a higher-resolution geometry raster becomes the presented image.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum UpscaleStyle {
    /// Present the multisampled raster itself, resampled along the VI scanout.
    #[default]
    CrispHd,
    /// Keep each native pixel's average color and neighborhood palette.
    NativeMatch,
}

impl UpscaleStyle {
    pub fn compose_mode(self) -> fn64_render_wgpu::PresentationComposeMode {
        match self {
            Self::CrispHd => fn64_render_wgpu::PresentationComposeMode::Direct,
            Self::NativeMatch => fn64_render_wgpu::PresentationComposeMode::NativeMean,
        }
    }
}

/// Presentation-only smoothing of the game's point-sampled 2D art (HUD text,
/// sprites) in the higher-resolution raster. Native resolution and guest
/// memory are unaffected.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SpriteFilter {
    /// The console's own nearest-texel look.
    Off,
    /// Bilinear between texels.
    Smooth,
    /// Rounds staircase diagonals and keeps straight strokes and corners sharp.
    #[default]
    EdgeSmooth,
}

impl SpriteFilter {
    pub fn presentation(self) -> fn64_render_wgpu::PresentationSpriteFilter {
        match self {
            Self::Off => fn64_render_wgpu::PresentationSpriteFilter::Off,
            Self::Smooth => fn64_render_wgpu::PresentationSpriteFilter::Smooth,
            Self::EdgeSmooth => fn64_render_wgpu::PresentationSpriteFilter::EdgeSmooth,
        }
    }
}

/// Screen-space anti-aliasing applied to the presented field.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum AntiAliasing {
    Off,
    /// Luma-edge FXAA over the field before it is resized to the window.
    #[default]
    Fxaa,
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
    /// The saved value while `overscan` holds a session override.
    #[serde(skip)]
    pub saved_overscan: Option<u32>,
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
    pub upscale_style: UpscaleStyle,
    pub sprite_filter: SpriteFilter,
    pub anti_aliasing: AntiAliasing,
    #[serde(skip)]
    pub geometry_control: Option<fn64_render_wgpu::PresentationGeometryControl>,
    #[serde(skip)]
    pub resolution_override: Option<RenderResolution>,
    /// Session override for `upscale_style`; never saved.
    #[serde(skip)]
    pub upscale_style_override: Option<UpscaleStyle>,
    /// Session override for `sprite_filter`; never saved.
    #[serde(skip)]
    pub sprite_filter_override: Option<SpriteFilter>,
    /// Session override for `anti_aliasing`; never saved.
    #[serde(skip)]
    pub anti_aliasing_override: Option<AntiAliasing>,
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
            saved_overscan: None,
            zoom_fill: false,
            display_filter: DisplayFilter::Sharp,
            hud: false,
            hud_override: None,
            game_cameras: BTreeMap::new(),
            game_resolutions: BTreeMap::new(),
            upscale_style: UpscaleStyle::CrispHd,
            sprite_filter: SpriteFilter::EdgeSmooth,
            anti_aliasing: AntiAliasing::Fxaa,
            geometry_control: None,
            resolution_override: None,
            upscale_style_override: None,
            sprite_filter_override: None,
            anti_aliasing_override: None,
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

    pub fn effective_upscale_style(&self) -> UpscaleStyle {
        self.upscale_style_override.unwrap_or(self.upscale_style)
    }

    /// An explicit settings edit replaces the session override, as a
    /// resolution edit does.
    pub fn set_upscale_style(&mut self, style: UpscaleStyle) {
        self.upscale_style_override = None;
        self.upscale_style = style;
        self.apply_resolution();
    }

    pub fn effective_sprite_filter(&self) -> SpriteFilter {
        self.sprite_filter_override.unwrap_or(self.sprite_filter)
    }

    pub fn set_sprite_filter(&mut self, filter: SpriteFilter) {
        self.sprite_filter_override = None;
        self.sprite_filter = filter;
        self.apply_resolution();
    }

    pub fn effective_anti_aliasing(&self) -> AntiAliasing {
        self.anti_aliasing_override.unwrap_or(self.anti_aliasing)
    }

    pub fn set_anti_aliasing(&mut self, anti_aliasing: AntiAliasing) {
        self.anti_aliasing_override = None;
        self.anti_aliasing = anti_aliasing;
    }

    pub fn apply_resolution(&self) {
        if let Some(control) = &self.geometry_control {
            use fn64_render_wgpu::PresentationGeometryScale;
            control.set_compose_mode(self.effective_upscale_style().compose_mode());
            control.set_sprite_filter(self.effective_sprite_filter().presentation());
            control.set_scale(match self.game_resolution() {
                RenderResolution::Native => None,
                RenderResolution::Double => Some(PresentationGeometryScale::X2),
                RenderResolution::Quadruple => Some(PresentationGeometryScale::X4),
            });
        }
    }

    /// Let the settings UI edit the persisted crop. An explicit crop edit
    /// takes effect in this session just like an explicit resolution edit.
    pub(crate) fn edit_settings<T>(&mut self, edit: impl FnOnce(&mut Self) -> T) -> T {
        let Some(saved) = self.saved_overscan.take() else {
            return edit(self);
        };
        let effective = std::mem::replace(&mut self.overscan, saved);
        let result = edit(self);
        if self.overscan == saved {
            self.overscan = effective;
            self.saved_overscan = Some(saved);
        }
        result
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
        let mut config = Self::path().map_or_else(Self::default, |path| Self::load_from(&path));
        if let Some(px) = overscan_override {
            println!("[fn64-shell] overscan={px} overrides the saved value for this session");
            config.saved_overscan = Some(std::mem::replace(&mut config.overscan, px));
        }
        config
    }

    fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<Self>(&text) {
                Ok(config) => {
                    println!("[fn64-shell] video config loaded from {}", path.display());
                    return config;
                }
                Err(error) => eprintln!(
                    "[fn64-shell] video config {} is malformed ({error}) -- using defaults",
                    path.display()
                ),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => eprintln!(
                "[fn64-shell] failed to read video config {}: {error} -- using defaults",
                path.display()
            ),
        }
        Self::default()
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
        if let Err(e) = write_atomic(&path, &self.saved_toml()) {
            eprintln!(
                "[fn64-shell] failed to save video config {}: {e}",
                path.display()
            );
        }
    }

    fn saved_toml(&self) -> String {
        let snapshot;
        let saved = match self.saved_overscan {
            Some(overscan) => {
                snapshot = Self {
                    overscan,
                    ..self.clone()
                };
                &snapshot
            }
            None => self,
        };
        toml::to_string_pretty(saved).expect("VideoConfig serializes to TOML")
    }
}

fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fs::create_dir_all(path.parent().expect("config path has a parent"))?;
    let (temp, mut file) = loop {
        let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_file_name(format!(".video.toml.{}.{serial}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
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
            saved_overscan: None,
            zoom_fill: true,
            display_filter: DisplayFilter::Smooth,
            hud: true,
            hud_override: Some(false),
            field_camera: CameraAspect::Original,
            game_cameras: BTreeMap::from([("test-game".into(), CameraAspect::Widescreen)]),
            game_resolutions: BTreeMap::from([("test-game".into(), RenderResolution::Quadruple)]),
            upscale_style: UpscaleStyle::NativeMatch,
            sprite_filter: SpriteFilter::EdgeSmooth,
            anti_aliasing: AntiAliasing::Fxaa,
            geometry_control: None,
            resolution_override: None,
            upscale_style_override: None,
            sprite_filter_override: None,
            anti_aliasing_override: None,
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
        assert_eq!(back.upscale_style, UpscaleStyle::NativeMatch);
        assert!(text.contains("upscale_style = \"native-match\""), "{text}");
        assert!(text.contains("\"4x\""), "{text}");
        assert_eq!(back.sprite_filter, SpriteFilter::EdgeSmooth);
        assert_eq!(back.anti_aliasing, AntiAliasing::Fxaa);
        assert!(text.contains("sprite_filter = \"edge-smooth\""), "{text}");
        assert!(text.contains("anti_aliasing = \"fxaa\""), "{text}");
        let legacy: VideoConfig = toml::from_str("[game_resolutions]\ntest-game = \"8x\"\n")
            .expect("legacy 8x config downgrades cleanly to 4x");
        assert_eq!(
            legacy.game_resolutions.get("test-game"),
            Some(&RenderResolution::Quadruple)
        );
    }

    #[test]
    fn sprite_filter_and_anti_aliasing_session_overrides_stay_unsaved() {
        assert_eq!(
            VideoConfig::default().sprite_filter,
            SpriteFilter::EdgeSmooth
        );
        assert_eq!(VideoConfig::default().anti_aliasing, AntiAliasing::Fxaa);
        let control = fn64_render_wgpu::PresentationGeometryControl::default();
        let mut video = VideoConfig {
            sprite_filter: SpriteFilter::Smooth,
            anti_aliasing: AntiAliasing::Off,
            sprite_filter_override: Some(SpriteFilter::EdgeSmooth),
            anti_aliasing_override: Some(AntiAliasing::Fxaa),
            geometry_control: Some(control.clone()),
            ..VideoConfig::default()
        };
        video.apply_resolution();
        assert_eq!(
            control.sprite_filter(),
            fn64_render_wgpu::PresentationSpriteFilter::EdgeSmooth
        );
        assert_eq!(video.effective_anti_aliasing(), AntiAliasing::Fxaa);
        let saved: VideoConfig = toml::from_str(&video.saved_toml()).unwrap();
        assert_eq!(saved.sprite_filter, SpriteFilter::Smooth);
        assert_eq!(saved.anti_aliasing, AntiAliasing::Off);
        assert_eq!(
            (saved.sprite_filter_override, saved.anti_aliasing_override),
            (None, None)
        );
        video.set_sprite_filter(SpriteFilter::Off);
        video.set_anti_aliasing(AntiAliasing::Off);
        assert_eq!(video.effective_sprite_filter(), SpriteFilter::Off);
        assert_eq!(video.effective_anti_aliasing(), AntiAliasing::Off);
        assert_eq!(
            control.sprite_filter(),
            fn64_render_wgpu::PresentationSpriteFilter::Off
        );
    }

    #[test]
    fn upscale_style_defaults_to_crisp_hd_and_session_overrides_stay_unsaved() {
        assert_eq!(VideoConfig::default().upscale_style, UpscaleStyle::CrispHd);
        assert_eq!(
            UpscaleStyle::CrispHd.compose_mode(),
            fn64_render_wgpu::PresentationComposeMode::Direct
        );
        let control = fn64_render_wgpu::PresentationGeometryControl::default();
        let mut video = VideoConfig {
            upscale_style_override: Some(UpscaleStyle::NativeMatch),
            geometry_control: Some(control.clone()),
            ..VideoConfig::default()
        };
        video.apply_resolution();
        assert_eq!(
            control.compose_mode(),
            fn64_render_wgpu::PresentationComposeMode::NativeMean
        );
        let saved: VideoConfig = toml::from_str(&video.saved_toml()).unwrap();
        assert_eq!(saved.upscale_style, UpscaleStyle::CrispHd);
        assert_eq!(saved.upscale_style_override, None);
        video.set_upscale_style(UpscaleStyle::CrispHd);
        assert_eq!(video.effective_upscale_style(), UpscaleStyle::CrispHd);
        assert_eq!(
            control.compose_mode(),
            fn64_render_wgpu::PresentationComposeMode::Direct
        );
    }

    #[test]
    fn video_saves_keep_session_overrides_out_of_the_file() {
        let mut video = VideoConfig {
            overscan: 0,
            saved_overscan: Some(4),
            resolution_override: Some(RenderResolution::Quadruple),
            ..VideoConfig::default()
        };
        let assert_saved = |video: &VideoConfig, crop| {
            let saved: VideoConfig = toml::from_str(&video.saved_toml()).unwrap();
            assert_eq!(saved.overscan, crop);
            assert_eq!(saved.resolution_override, None);
            assert_eq!(saved.display_filter, DisplayFilter::Smooth);
        };
        video.edit_settings(|settings| {
            assert_eq!(settings.overscan, 4);
            settings.display_filter = DisplayFilter::Smooth;
            assert_saved(settings, 4);
        });
        assert_eq!(video.overscan, 0);
        assert_saved(&video, 4);
        video.edit_settings(|settings| settings.overscan = 2);
        assert_eq!(video.overscan, 2);
        assert_saved(&video, 2);
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let back: VideoConfig = toml::from_str("overscan = 2\n").expect("deserializes");
        assert!(!back.hud_visible());
        assert_eq!(back.overscan, 2);
        assert!(!back.zoom_fill); // #[serde(default)] filled it
        assert_eq!(back.display_filter, DisplayFilter::Sharp);
        assert_eq!(back.upscale_style, UpscaleStyle::CrispHd);
        assert_eq!(back.sprite_filter, SpriteFilter::EdgeSmooth);
        assert_eq!(back.anti_aliasing, AntiAliasing::Fxaa);
    }
}

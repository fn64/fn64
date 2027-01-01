//! Player-facing video/display settings, persisted to TOML at
//! `~/.config/fn64/video.toml` (platform equivalent via `dirs`), edited live
//! from the settings overlay's Video tab. Mirrors [`crate::input_map::InputConfig`]'s
//! load/save/persist pattern.
//!
//! ## Why overscan is a setting, not a derived crop
//!
//! A guest can fill framebuffer columns 0..478 of a 480-wide line while the VI
//! scans out all 480, so the uncovered rightmost column presents stale RDRAM.
//! A real N64 hides that column behind the TV's overscan; fn64 shows the whole
//! scanned rectangle. Which columns are "overscan" is a *display policy*, not
//! something any RDP/VI oracle can adjudicate (the column IS genuinely
//! scanned) -- so it's a player setting with a default that hides the artifact,
//! not a geometry-derived crop. `overscan=0` presents the raw full scanout.

mod presets;
use fn64_ui::settings::SoloScreenCrop;
pub use presets::PresetHistory;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::{fs, io};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CameraAspect {
    #[default]
    Original,
    Widescreen,
    Ultrawide,
}

impl CameraAspect {
    pub const ALL: [Self; 3] = [Self::Original, Self::Widescreen, Self::Ultrawide];

    pub const fn ratio(self) -> (u32, u32) {
        match self {
            Self::Original => (4, 3),
            Self::Widescreen => (16, 9),
            Self::Ultrawide => (21, 9),
        }
    }

    pub const fn aspect_f32(self) -> f32 {
        let (n, d) = self.ratio();
        n as f32 / d as f32
    }

    /// Exact rational horizontal compression factor `(num, den)` relative to
    /// native 4:3: `4:3 -> (1, 1)`, `16:9 -> (3, 4)`, `21:9 -> (4, 7)`.
    pub const fn horizontal_scale_ratio(self) -> (u32, u32) {
        match self {
            Self::Original => (1, 1),
            Self::Widescreen => (3, 4),
            Self::Ultrawide => (4, 7),
        }
    }

    /// Exact rational inverse horizontal scale `(num, den)` for s5.10 texture
    /// step `dsdx`: `4:3 -> (1, 1)`, `16:9 -> (4, 3)`, `21:9 -> (7, 4)`.
    pub const fn texel_step_ratio(self) -> (u32, u32) {
        let (num, den) = self.horizontal_scale_ratio();
        (den, num)
    }

    pub const fn setting_variant(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Widescreen => "widescreen",
            Self::Ultrawide => "ultrawide",
        }
    }

    pub fn from_setting_variant(raw: &str) -> Option<Self> {
        match raw {
            "original" => Some(Self::Original),
            "widescreen" => Some(Self::Widescreen),
            "ultrawide" => Some(Self::Ultrawide),
            _ => None,
        }
    }

    pub fn window_size(self, height: u32, available_width: u32) -> (u32, u32) {
        let (n, d) = self.ratio();
        let (n, d) = (u64::from(n), u64::from(d));
        let width = (u64::from(height.max(1)) * n + d / 2) / d;
        if width <= u64::from(available_width.max(1)) {
            (width as u32, height.max(1))
        } else {
            let width = available_width.max(1);
            (width, ((u64::from(width) * d + n / 2) / n).max(1) as u32)
        }
    }
}

/// Presentation-only True Widescreen 3D aspect policy (`4:3 Classic`,
/// `16:9 Wide`, `21:9 Ultra`). Strictly presentation-scoped: never modifies
/// RDRAM, guest CPU/RSP state, save states, or lockstep simulation digests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum WidescreenMode {
    #[default]
    #[serde(rename = "classic", alias = "4:3", alias = "original")]
    #[value(name = "classic", alias = "4:3")]
    Classic,
    #[serde(rename = "16:9", alias = "wide", alias = "widescreen")]
    #[value(name = "16:9", alias = "wide")]
    Wide16x9,
    #[serde(rename = "21:9", alias = "ultra", alias = "ultrawide")]
    #[value(name = "21:9", alias = "ultra")]
    Ultra21x9,
}

impl WidescreenMode {
    pub const ALL: [Self; 3] = [Self::Classic, Self::Wide16x9, Self::Ultra21x9];

    pub const fn is_widened(self) -> bool {
        !matches!(self, Self::Classic)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Classic => "4:3 Classic",
            Self::Wide16x9 => "16:9 Wide",
            Self::Ultra21x9 => "21:9 Ultra",
        }
    }

    pub const fn presentation(self) -> fn64_render_wgpu::PresentationWidescreenMode {
        match self {
            Self::Classic => fn64_render_wgpu::PresentationWidescreenMode::Classic,
            Self::Wide16x9 => fn64_render_wgpu::PresentationWidescreenMode::Wide16x9,
            Self::Ultra21x9 => fn64_render_wgpu::PresentationWidescreenMode::Ultra21x9,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameShape {
    Original,
    Widescreen,
    Ultrawide,
    Stretch,
}

impl FrameShape {
    pub fn presentation(self) -> fn64_render_wgpu::PresentationFrameShape {
        match self {
            Self::Original => fn64_render_wgpu::PresentationFrameShape::Original,
            Self::Widescreen => fn64_render_wgpu::PresentationFrameShape::Widescreen,
            Self::Ultrawide => fn64_render_wgpu::PresentationFrameShape::Ultrawide,
            Self::Stretch => fn64_render_wgpu::PresentationFrameShape::Stretch,
        }
    }
}

/// The default right-edge crop: 4 native VI columns (~1.25% at 320px, ~0.83%
/// at 480px), matching CRT overscan margin tightly enough to hide the 1–4px
/// uncovered/smeared right-edge scanout strip while keeping HUDs unclipped.
pub(crate) const DEFAULT_OVERSCAN: u32 = 4;

/// Sampling used when the final VI field is resized to the window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayFilter {
    #[default]
    Sharp,
    Smooth,
}

impl DisplayFilter {
    pub fn presentation(self) -> fn64_render_wgpu::PresentationDisplayFilter {
        match self {
            Self::Sharp => fn64_render_wgpu::PresentationDisplayFilter::Sharp,
            Self::Smooth => fn64_render_wgpu::PresentationDisplayFilter::Smooth,
        }
    }
}

/// Concrete legal presentation geometry scale factor (`1×`, `2×`, or `4×`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResolvedScale {
    #[default]
    X1,
    X2,
    X4,
}

impl ResolvedScale {
    pub const fn factor(self) -> u32 {
        match self {
            Self::X1 => 1,
            Self::X2 => 2,
            Self::X4 => 4,
        }
    }

    pub const fn geometry_scale(self) -> Option<fn64_render_wgpu::PresentationGeometryScale> {
        match self {
            Self::X1 => None,
            Self::X2 => Some(fn64_render_wgpu::PresentationGeometryScale::X2),
            Self::X4 => Some(fn64_render_wgpu::PresentationGeometryScale::X4),
        }
    }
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
    #[serde(rename = "auto")]
    #[value(name = "auto")]
    Auto,
}

impl RenderResolution {
    /// Fixed scale when explicit; `None` when [`Self::Auto`] delegates to
    /// display-fit sizing.
    pub const fn fixed_scale(self) -> Option<ResolvedScale> {
        match self {
            Self::Native => Some(ResolvedScale::X1),
            Self::Double => Some(ResolvedScale::X2),
            Self::Quadruple => Some(ResolvedScale::X4),
            Self::Auto => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "1×",
            Self::Double => "2×",
            Self::Quadruple => "4×",
            Self::Auto => "Auto",
        }
    }
}

/// Optional swapchain present mode preference (`[video] present-mode` or
/// `--present-mode`). `Auto` follows the active [`crate::audio_config::LatencyPreset`];
/// explicit choices are honored only when reported as supported by the active
/// `wgpu::Surface` (VRR is never advertised or requested).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum PresentModePreference {
    #[default]
    Auto,
    Fifo,
    Mailbox,
    FifoRelaxed,
    Immediate,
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
    /// 2D-only edge-aware pixel-art upscaling for HUD, fonts, minimaps, and
    /// 2D sprites; leaves 3D perspective geometry untouched.
    #[serde(rename = "smart-2d", alias = "smart2d")]
    #[value(name = "smart-2d", alias = "smart2d")]
    Smart2d,
}

impl SpriteFilter {
    pub fn presentation(self) -> fn64_render_wgpu::PresentationSpriteFilter {
        match self {
            Self::Off => fn64_render_wgpu::PresentationSpriteFilter::Off,
            Self::Smooth => fn64_render_wgpu::PresentationSpriteFilter::Smooth,
            Self::EdgeSmooth => fn64_render_wgpu::PresentationSpriteFilter::EdgeSmooth,
            Self::Smart2d => fn64_render_wgpu::PresentationSpriteFilter::Smart2d,
        }
    }
}

/// Screen-space anti-aliasing applied to the presented field.
/// Defaults to `Off` so hardware 4x MSAA handles 3D edge smoothing without
/// double-stacking FXAA on top.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum AntiAliasing {
    #[default]
    Off,
    /// Luma-edge FXAA over the field before it is resized to the window.
    Fxaa,
}

impl AntiAliasing {
    pub fn presentation(self) -> fn64_render_wgpu::PresentationAntiAliasing {
        match self {
            Self::Off => fn64_render_wgpu::PresentationAntiAliasing::Off,
            Self::Fxaa => fn64_render_wgpu::PresentationAntiAliasing::Fxaa,
        }
    }
}

/// Hardware MSAA sample count for 2×/4× 3D presentation geometry rasters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum MsaaMode {
    #[serde(rename = "off")]
    #[value(name = "off")]
    Off,
    #[default]
    #[serde(rename = "4x")]
    #[value(name = "4x")]
    X4,
}

impl MsaaMode {
    pub fn presentation(self) -> fn64_render_wgpu::PresentationMsaa {
        match self {
            Self::Off => fn64_render_wgpu::PresentationMsaa::Off,
            Self::X4 => fn64_render_wgpu::PresentationMsaa::X4,
        }
    }
}

/// Presentation-only anisotropic filtering level (`off`, `4x`, `8x`, `16x`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum AnisotropicFiltering {
    #[default]
    #[serde(rename = "off")]
    #[value(name = "off")]
    Off,
    #[serde(rename = "4x")]
    #[value(name = "4x")]
    X4,
    #[serde(rename = "8x")]
    #[value(name = "8x")]
    X8,
    #[serde(rename = "16x")]
    #[value(name = "16x")]
    X16,
}

impl AnisotropicFiltering {
    pub fn presentation(self) -> fn64_render_wgpu::PresentationAnisotropy {
        match self {
            Self::Off => fn64_render_wgpu::PresentationAnisotropy::Off,
            Self::X4 => fn64_render_wgpu::PresentationAnisotropy::X4,
            Self::X8 => fn64_render_wgpu::PresentationAnisotropy::X8,
            Self::X16 => fn64_render_wgpu::PresentationAnisotropy::X16,
        }
    }
}

/// Presentation-only texture filter mode (`authentic`, `nearest`, `bilinear`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum TextureFilterMode {
    /// Authentic N64 3-point filtering (or point when requested by RDP).
    #[default]
    Authentic,
    /// Crisp nearest-texel sampling.
    Nearest,
    /// Smooth 4-tap bilinear filtering.
    Bilinear,
}

impl TextureFilterMode {
    pub fn presentation(self) -> fn64_render_wgpu::PresentationTextureFilter {
        match self {
            Self::Authentic => fn64_render_wgpu::PresentationTextureFilter::Authentic,
            Self::Nearest => fn64_render_wgpu::PresentationTextureFilter::Nearest,
            Self::Bilinear => fn64_render_wgpu::PresentationTextureFilter::Bilinear,
        }
    }
}

/// Presentation-only 32-bit color output & sky debanding mode (`off`, `auto`, `on`).
/// Defaults to `Auto`, enabling 32-bit precision + sky debanding at 2×/4× HD
/// while preserving authentic 16-bit VI dither at 1× native.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Color32BitMode {
    Off,
    #[default]
    Auto,
    On,
}

impl Color32BitMode {
    pub const fn resolve(self, scale_factor: u32) -> bool {
        match self {
            Self::Auto => scale_factor > 1,
            Self::Off => false,
            Self::On => true,
        }
    }
}

/// Presentation-only HLE geometry precision (`standard` vs `high-precision`
/// float vertex coordinates + 32-bit Z).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum GeometryPrecision {
    #[default]
    Standard,
    #[serde(alias = "float-32bit-z")]
    HighPrecision,
}

impl GeometryPrecision {
    pub fn presentation(self) -> fn64_render_wgpu::PresentationGeometryPrecision {
        match self {
            Self::Standard => fn64_render_wgpu::PresentationGeometryPrecision::Standard,
            Self::HighPrecision => {
                fn64_render_wgpu::PresentationGeometryPrecision::FloatVertex32BitZ
            }
        }
    }
}

/// Optional CRT scanline / aperture-grille / studio-monitor presentation shader.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum CrtMode {
    #[default]
    Off,
    Scanlines,
    ApertureGrille,
    StudioMonitor,
}

impl CrtMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Scanlines => "Scanlines",
            Self::ApertureGrille => "Aperture Grille",
            Self::StudioMonitor => "Studio Monitor CRT",
        }
    }

    pub fn presentation(self) -> fn64_render_wgpu::PresentationCrtMode {
        match self {
            Self::Off => fn64_render_wgpu::PresentationCrtMode::Off,
            Self::Scanlines => fn64_render_wgpu::PresentationCrtMode::Scanlines,
            Self::ApertureGrille => fn64_render_wgpu::PresentationCrtMode::ApertureGrille,
            Self::StudioMonitor => fn64_render_wgpu::PresentationCrtMode::StudioMonitor,
        }
    }
}

/// HDR swapchain output negotiation policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum HdrMode {
    #[default]
    Off,
    Auto,
}

impl HdrMode {
    pub fn presentation(self) -> fn64_render_wgpu::PresentationHdrMode {
        match self {
            Self::Off => fn64_render_wgpu::PresentationHdrMode::Off,
            Self::Auto => fn64_render_wgpu::PresentationHdrMode::Auto,
        }
    }
}

/// Optional presentation-only remaster lighting pass (subtle screen-space
/// contact shadows + soft highlight bloom). Strictly `Off` by default.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum RemasterLightingMode {
    #[default]
    Off,
    Subtle,
}

impl RemasterLightingMode {
    pub fn presentation(self) -> fn64_render_wgpu::RemasterLightingMode {
        match self {
            Self::Off => fn64_render_wgpu::RemasterLightingMode::Off,
            Self::Subtle => fn64_render_wgpu::RemasterLightingMode::Subtle,
        }
    }
}

/// Explicit opt-in 120 Hz guarded 3D transform interpolation policy.
///
/// Separate from [`FrameRateTarget`]: selecting `120 Hz` alone paces display
/// output without granting consent for the one-source-frame (17–50 ms) visual
/// delay required for guarded 3D motion interpolation. Strictly
/// `SettingScope::Presentation` (never affects simulation, saves, or netplay).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum MotionInterpolation {
    #[default]
    #[serde(rename = "off")]
    #[value(name = "off")]
    Off,
    #[serde(rename = "guarded-3d", alias = "guarded3d")]
    #[value(name = "guarded-3d", alias = "guarded3d")]
    Guarded3d,
}

impl MotionInterpolation {
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Guarded3d)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Guarded3d => "Guarded 3D",
        }
    }
}

/// Presentation-only target frame rate for host display pacing and
/// camera/model/HUD transform interpolation between guest ticks (`Native`,
/// `30 Hz`, `60 Hz`, `120 Hz`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum FrameRateTarget {
    #[default]
    #[serde(rename = "native")]
    #[value(name = "native")]
    Native,
    #[serde(rename = "30hz")]
    #[value(name = "30hz")]
    Hz30,
    #[serde(rename = "60hz")]
    #[value(name = "60hz")]
    Hz60,
    #[serde(rename = "120hz")]
    #[value(name = "120hz")]
    Hz120,
}

impl FrameRateTarget {
    pub const ALL: [Self; 4] = [Self::Native, Self::Hz30, Self::Hz60, Self::Hz120];

    pub const fn cycle_next(self) -> Self {
        match self {
            Self::Native => Self::Hz30,
            Self::Hz30 => Self::Hz60,
            Self::Hz60 => Self::Hz120,
            Self::Hz120 => Self::Native,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::Hz30 => "30 Hz",
            Self::Hz60 => "60 Hz",
            Self::Hz120 => "120 Hz",
        }
    }

    pub fn presentation(self) -> fn64_render_wgpu::FrameRateTarget {
        match self {
            Self::Native => fn64_render_wgpu::FrameRateTarget::Native,
            Self::Hz30 => fn64_render_wgpu::FrameRateTarget::Hz30,
            Self::Hz60 => fn64_render_wgpu::FrameRateTarget::Hz60,
            Self::Hz120 => fn64_render_wgpu::FrameRateTarget::Hz120,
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
    pub solo_screen_crop: SoloScreenCrop,
    pub crop_inset_px: u32,
    #[serde(skip)]
    pub solo_screen_crop_explicit: bool,
    #[serde(skip)]
    pub solo_screen_crop_override: Option<SoloScreenCrop>,
    #[serde(skip)]
    pub crop_inset_px_override: Option<u32>,
    #[serde(skip)]
    pub auto_crop: fn64_render_wgpu::SoloScreenCrop,
    #[serde(skip)]
    pub previous_crop: Option<SoloScreenCrop>,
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
    /// Presentation-only True Widescreen 3D toggle (`4:3 Classic`, `16:9 Wide`,
    /// `21:9 Ultra`). Never modifies guest RDRAM or simulation state.
    pub widescreen_mode: WidescreenMode,
    #[serde(skip)]
    pub widescreen_mode_override: Option<WidescreenMode>,
    pub display_filter: DisplayFilter,
    pub instant_replay: bool,
    #[serde(skip)]
    pub instant_replay_override: Option<bool>,
    pub hud: bool,
    #[serde(skip)]
    pub hud_override: Option<bool>,
    pub input_overlay: bool,
    #[serde(skip)]
    pub input_overlay_override: Option<bool>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub game_cameras: BTreeMap<String, CameraAspect>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub game_resolutions: BTreeMap<String, RenderResolution>,
    pub upscale_style: UpscaleStyle,
    pub sprite_filter: SpriteFilter,
    pub anisotropic_filtering: AnisotropicFiltering,
    pub texture_filter: TextureFilterMode,
    pub color_32bit: Color32BitMode,
    pub geometry_precision: GeometryPrecision,
    pub msaa: MsaaMode,
    pub anti_aliasing: AntiAliasing,
    pub vi_deblur: bool,
    pub crt: CrtMode,
    pub integer_scale: bool,
    pub hdr: HdrMode,
    pub remaster_lighting: RemasterLightingMode,
    pub frame_rate: FrameRateTarget,
    pub motion_interpolation: MotionInterpolation,
    pub present_mode: PresentModePreference,
    /// Explicit UI density scale (`compact` 1x, `couch` 1.25x [default], `tv` 1.5x).
    #[serde(alias = "ui-scale")]
    pub ui_scale: fn64_ui::couch::UiScaleMode,
    #[serde(skip)]
    pub geometry_control: Option<fn64_render_wgpu::PresentationGeometryControl>,
    /// Thread-safe Presentation-only frame-rate & compatibility handle attached
    /// whenever `WgpuBackend` is active (for both profiled and unprofiled titles).
    #[serde(skip)]
    pub interpolation_control: Option<fn64_render_wgpu::PresentationInterpolationControl>,
    #[serde(skip)]
    pub resolution_override: Option<RenderResolution>,
    /// Fallback 3D resolution when neither a session override nor a per-ROM
    /// saved preference exists. Defaults to `Native` (`1x`) for deterministic
    /// headless/test runs; interactive desktop play promotes it to `Auto` HD.
    #[serde(skip)]
    pub default_resolution: RenderResolution,
    /// Debounced display-fit target scale used when `game_resolution() == Auto`.
    #[serde(skip)]
    pub auto_resolved_scale: ResolvedScale,
    /// Optional runtime upper bound on `Auto` scale (used on Instant Play
    /// dynamic fallback when the player has no explicit per-game override).
    #[serde(skip)]
    pub auto_scale_cap: Option<ResolvedScale>,
    /// True when the player explicitly set `msaa` in config or during play.
    #[serde(skip)]
    pub msaa_explicit: bool,
    /// Runtime session-only MSAA suppression on Instant Play dynamic fallback
    /// when no explicit MSAA preference or override was set.
    #[serde(skip)]
    pub dynamic_fallback_msaa_off: bool,
    /// Session override for `upscale_style`; never saved.
    #[serde(skip)]
    pub upscale_style_override: Option<UpscaleStyle>,
    /// Session override for `sprite_filter`; never saved.
    #[serde(skip)]
    pub sprite_filter_override: Option<SpriteFilter>,
    /// Session override for `anisotropic_filtering`; never saved.
    #[serde(skip)]
    pub anisotropic_filtering_override: Option<AnisotropicFiltering>,
    /// Session override for `texture_filter`; never saved.
    #[serde(skip)]
    pub texture_filter_override: Option<TextureFilterMode>,
    /// Session override for `color_32bit`; never saved.
    #[serde(skip)]
    pub color_32bit_override: Option<Color32BitMode>,
    /// Session override for `geometry_precision`; never saved.
    #[serde(skip)]
    pub geometry_precision_override: Option<GeometryPrecision>,
    /// Session override for `msaa`; never saved.
    #[serde(skip)]
    pub msaa_override: Option<MsaaMode>,
    /// Session override for `anti_aliasing`; never saved.
    #[serde(skip)]
    pub anti_aliasing_override: Option<AntiAliasing>,
    /// Session override for `vi_deblur`; never saved.
    #[serde(skip)]
    pub vi_deblur_override: Option<bool>,
    /// Session override for `crt`; never saved.
    #[serde(skip)]
    pub crt_override: Option<CrtMode>,
    /// Session override for `integer_scale`; never saved.
    #[serde(skip)]
    pub integer_scale_override: Option<bool>,
    /// Session override for `hdr`; never saved.
    #[serde(skip)]
    pub hdr_override: Option<HdrMode>,
    /// Session override for `remaster_lighting`; never saved.
    #[serde(skip)]
    pub remaster_lighting_override: Option<RemasterLightingMode>,
    /// Session override for `frame_rate`; never saved.
    #[serde(skip)]
    pub frame_rate_override: Option<FrameRateTarget>,
    /// Session override for `motion_interpolation`; never saved.
    #[serde(skip)]
    pub motion_interpolation_override: Option<MotionInterpolation>,
    /// Session override for `present_mode`; never saved.
    #[serde(skip)]
    pub present_mode_override: Option<PresentModePreference>,
    /// Normalized SHA-256 of the booted ROM, which keys its saved 3D
    /// resolution in `game_resolutions`.
    #[serde(skip)]
    pub rom_sha: Option<String>,
    #[serde(skip)]
    pub field_camera: CameraAspect,
    /// Render scale of the currently staged field (`1`, `2`, or `4`), synced
    /// by the window presenter so WGSL VI de-blur never runs over 2×/4×
    /// MSAA-resolved enhanced geometry.
    #[serde(skip)]
    pub staged_render_scale: u32,
    /// When false, [`VideoConfig::save`] is a no-op -- a property of this
    /// in-memory copy (e.g. the `--demo` throwaway), not of the user's file.
    #[serde(skip, default = "persist_default")]
    pub persist: bool,
    /// Optional explicit config directory (e.g. from `--profile-dir`), isolating
    /// `video.toml` reads and writes from the host platform's default directory.
    #[serde(skip)]
    pub config_dir_override: Option<std::path::PathBuf>,
}

fn persist_default() -> bool {
    true
}

impl Default for VideoConfig {
    fn default() -> Self {
        VideoConfig {
            overscan: DEFAULT_OVERSCAN,
            solo_screen_crop: SoloScreenCrop::Off,
            crop_inset_px: 0,
            solo_screen_crop_explicit: false,
            solo_screen_crop_override: None,
            crop_inset_px_override: None,
            auto_crop: Default::default(),
            previous_crop: None,
            saved_overscan: None,
            zoom_fill: false,
            widescreen_mode: WidescreenMode::Classic,
            widescreen_mode_override: None,
            display_filter: DisplayFilter::Sharp,
            instant_replay: false,
            instant_replay_override: None,
            hud: false,
            hud_override: None,
            input_overlay: false,
            input_overlay_override: None,
            game_cameras: BTreeMap::new(),
            game_resolutions: BTreeMap::new(),
            upscale_style: UpscaleStyle::CrispHd,
            sprite_filter: SpriteFilter::EdgeSmooth,
            anisotropic_filtering: AnisotropicFiltering::Off,
            texture_filter: TextureFilterMode::Authentic,
            color_32bit: Color32BitMode::Auto,
            geometry_precision: GeometryPrecision::Standard,
            msaa: MsaaMode::X4,
            anti_aliasing: AntiAliasing::Off,
            vi_deblur: false,
            crt: CrtMode::Off,
            integer_scale: false,
            hdr: HdrMode::Off,
            remaster_lighting: RemasterLightingMode::Off,
            frame_rate: FrameRateTarget::Native,
            motion_interpolation: MotionInterpolation::Off,
            present_mode: PresentModePreference::Auto,
            ui_scale: fn64_ui::couch::UiScaleMode::default(),
            geometry_control: None,
            interpolation_control: None,
            resolution_override: None,
            default_resolution: RenderResolution::Native,
            auto_resolved_scale: ResolvedScale::X1,
            auto_scale_cap: None,
            msaa_explicit: false,
            dynamic_fallback_msaa_off: false,
            upscale_style_override: None,
            sprite_filter_override: None,
            anisotropic_filtering_override: None,
            texture_filter_override: None,
            color_32bit_override: None,
            geometry_precision_override: None,
            msaa_override: None,
            anti_aliasing_override: None,
            vi_deblur_override: None,
            crt_override: None,
            integer_scale_override: None,
            hdr_override: None,
            remaster_lighting_override: None,
            frame_rate_override: None,
            motion_interpolation_override: None,
            present_mode_override: None,
            rom_sha: None,
            field_camera: CameraAspect::Original,
            staged_render_scale: 1,
            persist: true,
            config_dir_override: None,
        }
    }
}

impl VideoConfig {
    pub fn replay_enabled(&self) -> bool {
        self.instant_replay_override.unwrap_or(self.instant_replay)
    }

    pub fn hud_visible(&self) -> bool {
        self.hud_override.unwrap_or(self.hud)
    }

    pub fn set_hud(&mut self, visible: bool) {
        self.hud_override = None;
        self.hud = visible;
    }

    /// Keep the HUD off this launch unless `--hud` asked for it. The saved
    /// choice is untouched, and F3 or the settings panel still turns it on.
    #[cfg_attr(fn64_game_linked, allow(dead_code))]
    pub fn start_with_hud_hidden(&mut self) {
        self.hud_override.get_or_insert(false);
    }

    pub fn input_overlay_visible(&self) -> bool {
        self.input_overlay_override.unwrap_or(self.input_overlay)
    }

    pub fn set_input_overlay(&mut self, visible: bool) {
        self.input_overlay_override = None;
        self.input_overlay = visible;
    }

    pub fn game_resolution(&self) -> RenderResolution {
        self.resolution_override
            .or_else(|| {
                self.resolution_key()
                    .and_then(|id| self.game_resolutions.get(id).copied())
            })
            .unwrap_or(self.default_resolution)
    }

    /// Apply interactive desktop player defaults without modifying saved user
    /// preferences or affecting deterministic headless/capture runs:
    /// - Unconfigured 3D internal resolution defaults to `Auto` (display-fit HD).
    /// - Online multiplayer room launches default Solo Screen to `Auto (My Seat)`
    ///   unless the player explicitly configured a solo-screen crop.
    pub fn apply_interactive_player_defaults(&mut self, in_online_room: bool) {
        self.apply_interactive_player_defaults_for_engine(in_online_room, false);
    }

    /// Apply interactive desktop player defaults with optional conservative
    /// dynamic-interpreter fallback capping (`2x` auto scale / `MSAA Off` when
    /// no explicit user override exists) so Instant Play stays responsive.
    pub fn apply_interactive_player_defaults_for_engine(
        &mut self,
        in_online_room: bool,
        dynamic_fallback: bool,
    ) {
        self.default_resolution = RenderResolution::Auto;
        if in_online_room
            && !self.solo_screen_crop_explicit
            && self.solo_screen_crop_override.is_none()
        {
            self.solo_screen_crop_override = Some(SoloScreenCrop::Auto);
        }
        if dynamic_fallback {
            self.apply_dynamic_fallback_cap();
        }
    }

    /// Cap auto render scale to `2x` and default MSAA to `Off` during Instant
    /// Play (dynamic interpreter) sessions unless the player explicitly
    /// configured a per-game or session override. Never mutates saved settings.
    pub fn apply_dynamic_fallback_cap(&mut self) {
        let has_explicit_scale = self.resolution_override.is_some()
            || self
                .resolution_key()
                .is_some_and(|id| self.game_resolutions.contains_key(id));
        if !has_explicit_scale {
            self.auto_scale_cap = Some(ResolvedScale::X2);
        }
        if !self.msaa_explicit && self.msaa_override.is_none() {
            self.dynamic_fallback_msaa_off = true;
        }
    }

    /// What this run's 3D resolution is saved under: the booted ROM, else the
    /// linked title's profile.
    pub fn resolution_key(&self) -> Option<&str> {
        match &self.rom_sha {
            Some(sha) => Some(sha),
            None => crate::widescreen::profile_id(),
        }
    }

    pub fn set_game_resolution(&mut self, id: &str, resolution: RenderResolution) {
        self.resolution_override = None;
        self.auto_scale_cap = None;
        self.game_resolutions.insert(id.into(), resolution);
        self.apply_resolution();
    }

    pub fn is_auto_resolution(&self) -> bool {
        self.game_resolution() == RenderResolution::Auto
    }

    pub fn effective_scale(&self) -> ResolvedScale {
        let base = self.game_resolution().fixed_scale().unwrap_or_else(|| {
            match self.auto_scale_cap {
                Some(cap) => self.auto_resolved_scale.min(cap),
                None => self.auto_resolved_scale,
            }
        });
        if self.geometry_control.is_some() && self.effective_widescreen_mode().is_widened() {
            base.max(ResolvedScale::X2)
        } else {
            base
        }
    }

    pub fn effective_widescreen_mode(&self) -> WidescreenMode {
        self.effective_widescreen_mode_for_profile(crate::widescreen::profile_id().is_some())
    }

    pub(crate) fn effective_widescreen_mode_for_profile(
        &self,
        has_title_profile: bool,
    ) -> WidescreenMode {
        if has_title_profile {
            return WidescreenMode::Classic;
        }
        self.widescreen_mode_override
            .unwrap_or(self.widescreen_mode)
    }

    pub fn set_widescreen_mode(&mut self, mode: WidescreenMode) {
        self.widescreen_mode_override = None;
        self.widescreen_mode = mode;
        if self.effective_widescreen_mode().is_widened() {
            if let Some(control) = &self.geometry_control {
                control.set_motion_capture_enabled(false);
                control.set_subframe_interpolation_state(
                    fn64_render_wgpu::SubframeInterpolationState::Inactive,
                );
            }
        }
        self.apply_resolution();
    }

    pub fn effective_scale_factor(&self) -> u32 {
        self.effective_scale().factor()
    }

    /// Update the debounced display-fit scale target. Applies immediately to
    /// geometry control only when Auto mode is active.
    pub fn set_auto_resolved_scale(&mut self, scale: ResolvedScale) {
        if self.auto_resolved_scale == scale {
            return;
        }
        self.auto_resolved_scale = scale;
        if self.is_auto_resolution() {
            self.apply_resolution();
        }
    }

    pub fn effective_present_mode(&self) -> PresentModePreference {
        self.present_mode_override.unwrap_or(self.present_mode)
    }

    pub fn set_present_mode(&mut self, mode: PresentModePreference) {
        self.present_mode_override = None;
        self.present_mode = mode;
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

    pub fn effective_anisotropic_filtering(&self) -> AnisotropicFiltering {
        self.anisotropic_filtering_override
            .unwrap_or(self.anisotropic_filtering)
    }

    pub fn set_anisotropic_filtering(&mut self, filtering: AnisotropicFiltering) {
        self.anisotropic_filtering_override = None;
        self.anisotropic_filtering = filtering;
        self.apply_resolution();
    }

    pub fn effective_texture_filter(&self) -> TextureFilterMode {
        self.texture_filter_override.unwrap_or(self.texture_filter)
    }

    pub fn set_texture_filter(&mut self, filter: TextureFilterMode) {
        self.texture_filter_override = None;
        self.texture_filter = filter;
        self.apply_resolution();
    }

    pub fn effective_color_32bit_mode(&self) -> Color32BitMode {
        self.color_32bit_override.unwrap_or(self.color_32bit)
    }

    /// Resolved 32-bit color output toggle for the host HD geometry raster.
    pub fn effective_color_32bit_for_geometry(&self) -> bool {
        self.effective_color_32bit_mode()
            .resolve(self.effective_scale_factor())
    }

    /// Resolved sky/gradient debanding toggle for the post-processing chain
    /// (preserves authentic 16-bit VI dither on 1× native fields in Auto mode).
    pub fn effective_color_32bit_for_post(&self) -> bool {
        self.effective_color_32bit_mode()
            .resolve(self.staged_render_scale)
    }

    pub fn set_color_32bit(&mut self, mode: Color32BitMode) {
        self.color_32bit_override = None;
        self.color_32bit = mode;
        self.apply_resolution();
    }

    pub fn effective_geometry_precision(&self) -> GeometryPrecision {
        self.geometry_precision_override
            .unwrap_or(self.geometry_precision)
    }

    pub fn set_geometry_precision(&mut self, precision: GeometryPrecision) {
        self.geometry_precision_override = None;
        self.geometry_precision = precision;
        self.apply_resolution();
    }

    /// Map the active 2D sprite filter into the Video Enhancements drawer enum.
    #[allow(dead_code)]
    pub fn hud_upscale_mode(&self) -> fn64_ui::couch::HudUpscaleMode {
        match self.effective_sprite_filter() {
            SpriteFilter::Off => fn64_ui::couch::HudUpscaleMode::Original,
            SpriteFilter::Smooth | SpriteFilter::EdgeSmooth => fn64_ui::couch::HudUpscaleMode::Sharp,
            SpriteFilter::Smart2d => fn64_ui::couch::HudUpscaleMode::Smart2D,
        }
    }

    /// Apply a Video Enhancements 2D HUD & sprite upscaling choice through the
    /// live `sprite_filter` setting.
    #[allow(dead_code)]
    pub fn set_hud_upscale(&mut self, mode: fn64_ui::couch::HudUpscaleMode) {
        let filter = match mode {
            fn64_ui::couch::HudUpscaleMode::Original => SpriteFilter::Off,
            fn64_ui::couch::HudUpscaleMode::Sharp => SpriteFilter::Smooth,
            fn64_ui::couch::HudUpscaleMode::Smart2D => SpriteFilter::Smart2d,
        };
        self.set_sprite_filter(filter);
    }

    /// Build an honest [`fn64_ui::couch::EnhancementsState`] reflecting which
    /// rendering backends are actually wired on this revision and which
    /// settings are locked during online matches.
    #[allow(dead_code)]
    pub fn enhancements_state(&self, in_match: bool) -> fn64_ui::couch::EnhancementsState<'static> {
        self.enhancements_state_with_widescreen(crate::widescreen::profile_id().is_some(), in_match)
    }

    /// Explicit-widescreen variant of [`Self::enhancements_state`] for callers
    /// and deterministic tests.
    #[allow(dead_code)]
    pub fn enhancements_state_with_widescreen(
        &self,
        widescreen_profiled: bool,
        in_match: bool,
    ) -> fn64_ui::couch::EnhancementsState<'static> {
        use fn64_ui::couch::{EnhancementsState, FeatureAvailability, WidescreenMode};

        let geometry = if self.geometry_control.is_some() {
            FeatureAvailability::Available
        } else {
            FeatureAvailability::Unavailable {
                reason: "Requires the wgpu geometry renderer",
            }
        };
        let widescreen_mode = if widescreen_profiled {
            match self.field_camera {
                CameraAspect::Original => WidescreenMode::Classic4x3,
                CameraAspect::Widescreen => WidescreenMode::Wide16x9,
                CameraAspect::Ultrawide => WidescreenMode::Ultra21x9,
            }
        } else {
            match self.effective_widescreen_mode_for_profile(false) {
                self::WidescreenMode::Classic => WidescreenMode::Classic4x3,
                self::WidescreenMode::Wide16x9 => WidescreenMode::Wide16x9,
                self::WidescreenMode::Ultra21x9 => WidescreenMode::Ultra21x9,
            }
        };
        let state = EnhancementsState {
            widescreen_mode,
            widescreen: if widescreen_profiled {
                FeatureAvailability::Available
            } else {
                geometry
            },
            solo_screen_crop_availability: FeatureAvailability::Available,
            anisotropic_16x: self.effective_anisotropic_filtering() == AnisotropicFiltering::X16,
            anisotropic_16x_availability: geometry,
            deband_32bit: self.effective_color_32bit_for_post(),
            deband_32bit_availability: FeatureAvailability::Available,
            float_precision: self.effective_geometry_precision()
                == GeometryPrecision::HighPrecision,
            float_precision_availability: geometry,
            remaster_lighting: self.effective_remaster_lighting() == RemasterLightingMode::Subtle,
            remaster_lighting_availability: FeatureAvailability::Available,
            hud_upscale: self.hud_upscale_mode(),
            hud_upscale_availability: geometry,
            studio_monitor_crt: self.effective_crt() == CrtMode::StudioMonitor,
            studio_monitor_crt_availability: FeatureAvailability::Available,
            smooth_motion_availability: geometry,
        };
        if in_match {
            state.locked_for_match("Locked during online matches")
        } else {
            state
        }
    }

    pub fn effective_anti_aliasing(&self) -> AntiAliasing {
        self.anti_aliasing_override.unwrap_or(self.anti_aliasing)
    }

    pub fn set_anti_aliasing(&mut self, anti_aliasing: AntiAliasing) {
        self.anti_aliasing_override = None;
        self.anti_aliasing = anti_aliasing;
    }

    pub fn effective_msaa(&self) -> MsaaMode {
        if let Some(override_msaa) = self.msaa_override {
            return override_msaa;
        }
        if !self.msaa_explicit && self.dynamic_fallback_msaa_off {
            return MsaaMode::Off;
        }
        self.msaa
    }

    pub fn set_msaa(&mut self, msaa: MsaaMode) {
        self.msaa_override = None;
        self.msaa_explicit = true;
        self.dynamic_fallback_msaa_off = false;
        self.msaa = msaa;
        self.apply_resolution();
    }

    pub fn effective_vi_deblur(&self) -> bool {
        self.vi_deblur_override.unwrap_or(self.vi_deblur)
    }

    pub fn set_vi_deblur(&mut self, enabled: bool) {
        self.vi_deblur_override = None;
        self.vi_deblur = enabled;
        self.apply_resolution();
    }

    pub fn effective_crt(&self) -> CrtMode {
        self.crt_override.unwrap_or(self.crt)
    }

    pub fn set_crt(&mut self, crt: CrtMode) {
        self.crt_override = None;
        self.crt = crt;
    }

    pub fn effective_integer_scale(&self) -> bool {
        self.integer_scale_override.unwrap_or(self.integer_scale)
    }

    pub fn set_integer_scale(&mut self, enabled: bool) {
        self.integer_scale_override = None;
        self.integer_scale = enabled;
    }

    pub fn effective_hdr(&self) -> HdrMode {
        self.hdr_override.unwrap_or(self.hdr)
    }

    pub fn set_hdr(&mut self, hdr: HdrMode) {
        self.hdr_override = None;
        self.hdr = hdr;
    }

    pub fn effective_remaster_lighting(&self) -> RemasterLightingMode {
        self.remaster_lighting_override
            .unwrap_or(self.remaster_lighting)
    }

    pub fn set_remaster_lighting(&mut self, mode: RemasterLightingMode) {
        self.remaster_lighting_override = None;
        self.remaster_lighting = mode;
    }

    pub fn effective_frame_rate(&self) -> FrameRateTarget {
        self.frame_rate_override.unwrap_or(self.frame_rate)
    }

    pub fn set_frame_rate(&mut self, target: FrameRateTarget) {
        self.frame_rate_override = None;
        self.frame_rate = target;
        let pres = target.presentation();
        if let Some(control) = &self.interpolation_control {
            control.set_frame_rate_target(pres);
        }
        self.apply_resolution();
    }

    pub fn effective_motion_interpolation(&self) -> MotionInterpolation {
        if self.effective_widescreen_mode().is_widened() {
            return MotionInterpolation::Off;
        }
        self.motion_interpolation_override
            .unwrap_or(self.motion_interpolation)
    }

    pub fn set_motion_interpolation(&mut self, mode: MotionInterpolation) {
        self.motion_interpolation_override = None;
        self.motion_interpolation = mode;
        if mode == MotionInterpolation::Off {
            if let Some(control) = &self.geometry_control {
                control.set_motion_capture_enabled(false);
                control.set_subframe_interpolation_state(
                    fn64_render_wgpu::SubframeInterpolationState::Inactive,
                );
            }
        }
    }

    /// Snapshot automatic runtime [`fn64_render_wgpu::FrameRateCompatibility`]
    /// for the active target frame rate.
    pub fn frame_rate_compatibility(&self) -> fn64_render_wgpu::FrameRateCompatibility {
        if let Some(control) = &self.interpolation_control {
            control.compatibility()
        } else if let Some(control) = &self.geometry_control {
            control.frame_rate_compatibility()
        } else {
            fn64_render_wgpu::FrameRateCompatibility::classify(
                self.effective_frame_rate().presentation(),
                None,
                fn64_render_wgpu::SceneTransformPipeline::NoneObserved,
                fn64_render_wgpu::SubframeInterpolationState::Inactive,
            )
        }
    }

    pub fn effective_solo_screen_crop(&self) -> SoloScreenCrop {
        self.solo_screen_crop_override
            .unwrap_or(self.solo_screen_crop)
    }

    pub fn set_solo_screen_crop(&mut self, mode: SoloScreenCrop) {
        let current = self.effective_solo_screen_crop();
        if current != SoloScreenCrop::Off {
            self.previous_crop = Some(current);
        }
        self.solo_screen_crop_explicit = true;
        self.solo_screen_crop_override = None;
        self.solo_screen_crop = mode;
    }

    pub fn toggle_solo_screen_crop(&mut self) {
        let mode = if self.effective_solo_screen_crop() == SoloScreenCrop::Off {
            self.previous_crop.unwrap_or(
                if self.auto_crop == fn64_render_wgpu::SoloScreenCrop::Off {
                    SoloScreenCrop::QuadP1
                } else {
                    SoloScreenCrop::Auto
                },
            )
        } else {
            SoloScreenCrop::Off
        };
        self.set_solo_screen_crop(mode);
    }

    pub fn crop_settings(&self) -> fn64_render_wgpu::CropSettings {
        use fn64_render_wgpu::SoloScreenCrop as Crop;
        use SoloScreenCrop::*;
        let mode = match self.effective_solo_screen_crop() {
            Off => Crop::Off,
            Auto => self.auto_crop,
            QuadP1 => Crop::QuadP1,
            QuadP2 => Crop::QuadP2,
            QuadP3 => Crop::QuadP3,
            QuadP4 => Crop::QuadP4,
            Split2pTop => Crop::Split2pTop,
            Split2pBottom => Crop::Split2pBottom,
            Split2pLeft => Crop::Split2pLeft,
            Split2pRight => Crop::Split2pRight,
        };
        fn64_render_wgpu::CropSettings {
            mode,
            inset_px: self.crop_inset_px_override.unwrap_or(self.crop_inset_px),
        }
    }

    pub fn post_process_config(&self) -> fn64_render_wgpu::PostProcessConfig {
        // Run at most one VI de-blur mechanism and never sharpen 2x/4x
        // MSAA-resolved edges: under `WgpuBackend` (`geometry_control` set), its
        // CPU VI scanout bypasses VI resampling, dither restore, divot, and VI
        // AA on native 1x fields. Without it (`ReferenceBackend` or `--demo`),
        // WGSL `post_vi_deblur.wgsl` sharpens blurred horizontal transitions
        // instead.
        let wgsl_vi_deblur = self.effective_vi_deblur()
            && self.geometry_control.is_none()
            && self.staged_render_scale <= 1;
        fn64_render_wgpu::PostProcessConfig {
            crop: self.crop_settings(),
            display_filter: self.display_filter.presentation(),
            anti_aliasing: self.effective_anti_aliasing().presentation(),
            vi_deblur: wgsl_vi_deblur,
            deband: self.effective_color_32bit_for_post(),
            crt: self.effective_crt().presentation(),
            integer_scale: self.effective_integer_scale(),
            hdr: self.effective_hdr().presentation(),
            remaster_lighting: self.effective_remaster_lighting().presentation(),
        }
    }

    pub fn apply_resolution(&self) {
        if let Some(control) = &self.geometry_control {
            control.set_compose_mode(self.effective_upscale_style().compose_mode());
            control.set_sprite_filter(self.effective_sprite_filter().presentation());
            control.set_anisotropy(self.effective_anisotropic_filtering().presentation());
            control.set_texture_filter(self.effective_texture_filter().presentation());
            control.set_color_32bit(self.effective_color_32bit_for_geometry());
            control.set_geometry_precision(self.effective_geometry_precision().presentation());
            control.set_msaa(self.effective_msaa().presentation());
            control.set_vi_deblur(self.effective_vi_deblur());
            control.set_widescreen_mode(self.effective_widescreen_mode().presentation());
            control.set_frame_rate_target(self.effective_frame_rate().presentation());
            control.set_scale(self.effective_scale().geometry_scale());
        }
    }

    /// The overscan value displayed in settings: the persisted crop even when
    /// a one-shot CLI override is active for this session.
    pub fn editable_overscan(&self) -> u32 {
        self.saved_overscan.unwrap_or(self.overscan)
    }

    /// Apply an explicit settings edit to overscan, replacing any one-shot
    /// session override just like [`Self::set_game_resolution`].
    pub fn set_overscan(&mut self, overscan: u32) {
        self.saved_overscan = None;
        self.overscan = overscan;
    }

    pub fn frame_shape(&self) -> FrameShape {
        match self.field_camera {
            CameraAspect::Widescreen => FrameShape::Widescreen,
            CameraAspect::Ultrawide => FrameShape::Ultrawide,
            CameraAspect::Original => {
                if self.zoom_fill && crate::widescreen::profile_id().is_none() {
                    FrameShape::Stretch
                } else {
                    FrameShape::Original
                }
            }
        }
    }

    /// `~/.config/fn64/fn64.toml` (platform equivalent via `dirs`).
    pub fn config_dir() -> Option<std::path::PathBuf> {
        Some(dirs::config_dir()?.join("fn64"))
    }

    /// Legacy `~/.config/fn64/video.toml` path (used only as read fallback when
    /// `fn64.toml` does not yet exist).
    pub fn path() -> Option<std::path::PathBuf> {
        Some(Self::config_dir()?.join("video.toml"))
    }

    fn effective_config_dir(&self) -> Option<std::path::PathBuf> {
        match &self.config_dir_override {
            Some(dir) => Some(dir.clone()),
            None => Self::config_dir(),
        }
    }

    /// Load the saved config from the platform config directory, then apply
    /// `overscan_override` if the resolved configuration supplied one.
    pub fn load(overscan_override: Option<u32>) -> Self {
        Self::load_in(None, overscan_override)
    }

    /// Load the saved config from `config_dir_override` (if set, e.g. from
    /// `--profile-dir`) or the platform config directory, pinning future
    /// [`Self::save`] calls to that exact directory.
    ///
    /// Reads `<config_dir>/fn64.toml` when present (the consolidated user
    /// config), falling back to legacy `<config_dir>/video.toml` only when
    /// `fn64.toml` does not yet exist.
    pub fn load_in(config_dir_override: Option<&Path>, overscan_override: Option<u32>) -> Self {
        let dir = match config_dir_override {
            Some(dir) => Some(dir.to_path_buf()),
            None => Self::config_dir(),
        };
        let mut config = dir.map_or_else(Self::default, |dir| Self::load_from_dir(&dir));
        config.config_dir_override = config_dir_override.map(Path::to_path_buf);
        if let Some(px) = overscan_override {
            println!("[fn64-shell] overscan={px} overrides the saved value for this session");
            config.saved_overscan = Some(std::mem::replace(&mut config.overscan, px));
        }
        config
    }

    fn load_from_dir(dir: &Path) -> Self {
        let unified = dir.join("fn64.toml");
        if unified.is_file() {
            match fs::read_to_string(&unified) {
                Ok(text) => match toml::from_str::<crate::cli::FileConfig>(&text) {
                    Ok(file) => {
                        let mut config = Self {
                            instant_replay: file.video.instant_replay.unwrap_or(false),
                            ..Self::default()
                        };
                        if let Some(hud) = file.video.hud {
                            config.hud = hud;
                        }
                        if let Some(input_overlay) = file.video.input_overlay {
                            config.input_overlay = input_overlay;
                        }
                        if let Some(overscan) = file.video.overscan {
                            config.overscan = overscan;
                        }
                        config.solo_screen_crop_explicit = file.video.solo_screen_crop.is_some();
                        config.solo_screen_crop = file.video.solo_screen_crop.unwrap_or_default();
                        config.crop_inset_px = file.video.crop_inset_px.unwrap_or_default();
                        if let Some(zoom_fill) = file.video.zoom_fill {
                            config.zoom_fill = zoom_fill;
                        }
                        if let Some(widescreen_mode) = file.video.widescreen_mode {
                            config.widescreen_mode = widescreen_mode;
                        }
                        if let Some(display_filter) = file.video.display_filter {
                            config.display_filter = display_filter;
                        }
                        if let Some(style) = file.video.upscale_style {
                            config.upscale_style = style;
                        }
                        if let Some(filter) = file.video.sprite_filter {
                            config.sprite_filter = filter;
                        }
                        if let Some(af) = file.video.anisotropic_filtering {
                            config.anisotropic_filtering = af;
                        }
                        if let Some(tf) = file.video.texture_filter {
                            config.texture_filter = tf;
                        }
                        if let Some(c32) = file.video.color_32bit {
                            config.color_32bit = c32;
                        }
                        if let Some(gp) = file.video.geometry_precision {
                            config.geometry_precision = gp;
                        }
                        if let Some(msaa) = file.video.msaa {
                            config.msaa = msaa;
                            config.msaa_explicit = true;
                        }
                        if let Some(aa) = file.video.anti_aliasing {
                            config.anti_aliasing = aa;
                        }
                        if let Some(vi_deblur) = file.video.vi_deblur {
                            config.vi_deblur = vi_deblur;
                        }
                        if let Some(crt) = file.video.crt {
                            config.crt = crt;
                        }
                        if let Some(integer_scale) = file.video.integer_scale {
                            config.integer_scale = integer_scale;
                        }
                        if let Some(hdr) = file.video.hdr {
                            config.hdr = hdr;
                        }
                        if let Some(remaster_lighting) = file.video.remaster_lighting {
                            config.remaster_lighting = remaster_lighting;
                        }
                        if let Some(frame_rate) = file.video.frame_rate {
                            config.frame_rate = frame_rate;
                        }
                        if let Some(motion) = file.video.motion_interpolation {
                            config.motion_interpolation = motion;
                        }
                        if let Some(present_mode) = file.video.present_mode {
                            config.present_mode = present_mode;
                        }
                        if let Some(ui_scale) = file.video.ui_scale {
                            config.ui_scale = ui_scale;
                        }
                        for (sha, game) in crate::cli::FileConfig::normalized_games(file.game, false)
                        {
                            if let Some(cam) = game.camera {
                                config.game_cameras.insert(sha.clone(), cam);
                            }
                            if let Some(res) = game.render_scale {
                                config.game_resolutions.insert(sha, res);
                            }
                        }
                        println!(
                            "[fn64-shell] video preferences loaded from {}",
                            unified.display()
                        );
                        return config;
                    }
                    Err(error) => eprintln!(
                        "[fn64-shell] fn64.toml {} is malformed ({error}) -- using default video settings",
                        unified.display()
                    ),
                },
                Err(error) => eprintln!(
                    "[fn64-shell] failed to read {}: {error} -- using default video settings",
                    unified.display()
                ),
            }
            return Self::default();
        }
        Self::load_from(&dir.join("video.toml"))
    }

    fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<Self>(&text) {
                Ok(mut config) => {
                    if let Ok(raw) = toml::from_str::<toml::Table>(&text) {
                        config.msaa_explicit = raw.contains_key("msaa");
                    }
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

    /// Persist user video preferences into `<config_dir>/fn64.toml`, preserving
    /// all unrelated sections (`[boot]`, `[audio]`, `[input]`, `[diagnostics]`,
    /// `[game.<sha>.settings]`). Failures are logged, never fatal.
    pub fn save(&self) {
        if !self.persist {
            return;
        }
        let Some(dir) = self.effective_config_dir() else {
            eprintln!(
                "[fn64-shell] no config directory on this platform -- video config not saved"
            );
            return;
        };
        let path = dir.join("fn64.toml");
        if let Err(e) = self.save_into_fn64_toml(&path) {
            eprintln!(
                "[fn64-shell] failed to save video config {}: {e}",
                path.display()
            );
        }
    }

    fn save_into_fn64_toml(&self, path: &Path) -> io::Result<()> {
        let mut root = crate::cli::read_fn64_toml_for_edit(path)?;

        let saved_overscan = self.saved_overscan.unwrap_or(self.overscan);
        let video_table = match root.get_mut("video") {
            Some(toml::Value::Table(t)) => t,
            _ => {
                root.insert("video".into(), toml::Value::Table(toml::Table::new()));
                match root.get_mut("video") {
                    Some(toml::Value::Table(t)) => t,
                    _ => unreachable!(),
                }
            }
        };
        video_table.insert(
            crate::instant_replay::SETTING.key.into(),
            toml::Value::Boolean(self.instant_replay),
        );
        video_table.insert("hud".into(), toml::Value::Boolean(self.hud));
        video_table.insert(
            "input-overlay".into(),
            toml::Value::Boolean(self.input_overlay),
        );
        video_table.insert(
            "overscan".into(),
            toml::Value::Integer(i64::from(saved_overscan)),
        );
        video_table.insert(
            "solo-screen-crop".into(),
            toml::Value::String(self.solo_screen_crop.key().into()),
        );
        video_table.insert(
            "crop-inset-px".into(),
            toml::Value::Integer(self.crop_inset_px.into()),
        );
        video_table.insert("zoom-fill".into(), toml::Value::Boolean(self.zoom_fill));
        video_table.insert(
            "widescreen-mode".into(),
            toml::Value::try_from(self.widescreen_mode).expect("serialize widescreen_mode"),
        );
        video_table.insert(
            "display-filter".into(),
            toml::Value::try_from(self.display_filter).expect("serialize display_filter"),
        );
        video_table.insert(
            "upscale-style".into(),
            toml::Value::try_from(self.upscale_style).expect("serialize upscale_style"),
        );
        video_table.insert(
            "sprite-filter".into(),
            toml::Value::try_from(self.sprite_filter).expect("serialize sprite_filter"),
        );
        video_table.insert(
            "anisotropic-filtering".into(),
            toml::Value::try_from(self.anisotropic_filtering)
                .expect("serialize anisotropic_filtering"),
        );
        video_table.insert(
            "texture-filter".into(),
            toml::Value::try_from(self.texture_filter).expect("serialize texture_filter"),
        );
        video_table.insert(
            "color-32bit".into(),
            toml::Value::try_from(self.color_32bit).expect("serialize color_32bit"),
        );
        video_table.insert(
            "geometry-precision".into(),
            toml::Value::try_from(self.geometry_precision).expect("serialize geometry_precision"),
        );
        video_table.insert(
            "msaa".into(),
            toml::Value::try_from(self.msaa).expect("serialize msaa"),
        );
        video_table.insert(
            "anti-aliasing".into(),
            toml::Value::try_from(self.anti_aliasing).expect("serialize anti_aliasing"),
        );
        video_table.insert("vi-deblur".into(), toml::Value::Boolean(self.vi_deblur));
        video_table.insert(
            "crt".into(),
            toml::Value::try_from(self.crt).expect("serialize crt"),
        );
        video_table.insert(
            "integer-scale".into(),
            toml::Value::Boolean(self.integer_scale),
        );
        video_table.insert(
            "hdr".into(),
            toml::Value::try_from(self.hdr).expect("serialize hdr"),
        );
        video_table.insert(
            "remaster-lighting".into(),
            toml::Value::try_from(self.remaster_lighting).expect("serialize remaster_lighting"),
        );
        video_table.insert(
            "frame-rate".into(),
            toml::Value::try_from(self.frame_rate).expect("serialize frame_rate"),
        );
        video_table.insert(
            "motion-interpolation".into(),
            toml::Value::try_from(self.motion_interpolation)
                .expect("serialize motion_interpolation"),
        );
        video_table.insert(
            "present-mode".into(),
            toml::Value::try_from(self.present_mode).expect("serialize present_mode"),
        );
        video_table.insert(
            "ui-scale".into(),
            toml::Value::try_from(self.ui_scale).expect("serialize ui_scale"),
        );

        let has_valid_game_entries = self
            .game_cameras
            .keys()
            .chain(self.game_resolutions.keys())
            .any(|k| fn64_boot_harness::is_valid_sha256_hex(k));
        if has_valid_game_entries {
            let game_table = match root.get_mut("game") {
                Some(toml::Value::Table(t)) => t,
                _ => {
                    root.insert("game".into(), toml::Value::Table(toml::Table::new()));
                    match root.get_mut("game") {
                        Some(toml::Value::Table(t)) => t,
                        _ => unreachable!(),
                    }
                }
            };
            for (sha, &cam) in &self.game_cameras {
                if !fn64_boot_harness::is_valid_sha256_hex(sha) {
                    continue;
                }
                let entry = game_table
                    .entry(sha.clone())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                if let toml::Value::Table(t) = entry {
                    t.insert(
                        "camera".into(),
                        toml::Value::try_from(cam).expect("serialize game camera"),
                    );
                }
            }
            for (sha, &res) in &self.game_resolutions {
                if !fn64_boot_harness::is_valid_sha256_hex(sha) {
                    continue;
                }
                let entry = game_table
                    .entry(sha.clone())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                if let toml::Value::Table(t) = entry {
                    t.insert(
                        "render-scale".into(),
                        toml::Value::try_from(res).expect("serialize game render-scale"),
                    );
                }
            }
        }

        let rendered = toml::to_string_pretty(&root).expect("serialize fn64.toml");
        write_atomic(path, &rendered)
    }

    #[cfg(test)]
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

fn read_preferences(path: &Path) -> io::Result<toml::Table> {
    Ok(match fs::read_to_string(path) {
        Ok(text) => toml::from_str::<toml::Table>(&text).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("refusing to overwrite malformed {}: {err}", path.display()),
            )
        })?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => toml::Table::new(),
        Err(err) => return Err(err),
    })
}

/// Persist one validated declarative title setting under
/// `[game.<rom_sha256>.settings]` in `<config_dir>/fn64.toml`.
pub fn save_title_setting(
    config_dir: Option<&Path>,
    rom_sha256: &str,
    key: &str,
    value: &fn64_ui::SettingValue,
) -> io::Result<()> {
    assert!(
        fn64_boot_harness::is_valid_sha256_hex(rom_sha256),
        "save_title_setting: invalid ROM SHA-256 {rom_sha256:?}"
    );
    let Some(dir) = config_dir
        .map(Path::to_path_buf)
        .or_else(VideoConfig::config_dir)
    else {
        return Ok(());
    };
    let path = dir.join("fn64.toml");
    let mut root = crate::cli::read_fn64_toml_for_edit(&path)?;
    let game_table = match root.get_mut("game") {
        Some(toml::Value::Table(t)) => t,
        _ => {
            root.insert("game".into(), toml::Value::Table(toml::Table::new()));
            match root.get_mut("game") {
                Some(toml::Value::Table(t)) => t,
                _ => unreachable!(),
            }
        }
    };
    let per_game = game_table
        .entry(rom_sha256.to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let toml::Value::Table(per_game_table) = per_game else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected table at [game.{rom_sha256}]"),
        ));
    };
    let settings = per_game_table
        .entry("settings".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let toml::Value::Table(settings_table) = settings else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected table at [game.{rom_sha256}.settings]"),
        ));
    };
    let toml_val = match value {
        fn64_ui::SettingValue::Bool(b) => toml::Value::Boolean(*b),
        fn64_ui::SettingValue::Enum(s) => toml::Value::String(s.clone()),
        fn64_ui::SettingValue::Int(i) => toml::Value::Integer(*i),
        fn64_ui::SettingValue::Float(f) => toml::Value::Float(f64::from(*f)),
    };
    settings_table.insert(key.to_owned(), toml_val);
    let rendered = toml::to_string_pretty(&root).expect("serialize fn64.toml");
    write_atomic(&path, &rendered)
}

/// Read the persisted per-game cartridge Save Chip override from
/// `[game.<rom_sha256>.settings] save-type` in `<config_dir>/fn64.toml`.
/// Returns [`fn64_ui::couch::SaveChipChoice::Auto`] when unset or absent.
pub fn load_game_save_type(
    config_dir: Option<&Path>,
    rom_sha256: &str,
) -> fn64_ui::couch::SaveChipChoice {
    if !fn64_boot_harness::is_valid_sha256_hex(rom_sha256) {
        return fn64_ui::couch::SaveChipChoice::Auto;
    }
    let Some(dir) = config_dir
        .map(Path::to_path_buf)
        .or_else(VideoConfig::config_dir)
    else {
        return fn64_ui::couch::SaveChipChoice::Auto;
    };
    let path = dir.join("fn64.toml");
    let Ok(root) = read_preferences(&path) else {
        return fn64_ui::couch::SaveChipChoice::Auto;
    };
    root.get("game")
        .and_then(toml::Value::as_table)
        .and_then(|games| games.get(rom_sha256))
        .and_then(toml::Value::as_table)
        .and_then(|game| game.get("settings"))
        .and_then(toml::Value::as_table)
        .and_then(|settings| settings.get("save-type"))
        .and_then(toml::Value::as_str)
        .and_then(fn64_ui::couch::SaveChipChoice::from_toml_token)
        .unwrap_or(fn64_ui::couch::SaveChipChoice::Auto)
}

/// Persist or clear `[game.<rom_sha256>.settings] save-type` in
/// `<config_dir>/fn64.toml`. Selecting `Auto` removes the explicit override so
/// cartridge boot-code auto-detection applies on the next launch.
pub fn save_game_save_type(
    config_dir: Option<&Path>,
    rom_sha256: &str,
    choice: fn64_ui::couch::SaveChipChoice,
) -> io::Result<()> {
    assert!(
        fn64_boot_harness::is_valid_sha256_hex(rom_sha256),
        "save_game_save_type: invalid ROM SHA-256 {rom_sha256:?}"
    );
    let Some(dir) = config_dir
        .map(Path::to_path_buf)
        .or_else(VideoConfig::config_dir)
    else {
        return Ok(());
    };
    let path = dir.join("fn64.toml");
    let mut root = crate::cli::read_fn64_toml_for_edit(&path)?;
    match choice.toml_token() {
        Some(token) => {
            let game_table = root
                .entry("game".to_owned())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "expected table at [game]")
                })?;
            let per_game = game_table
                .entry(rom_sha256.to_owned())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("expected table at [game.{rom_sha256}]"),
                    )
                })?;
            let settings = per_game
                .entry("settings".to_owned())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("expected table at [game.{rom_sha256}.settings]"),
                    )
                })?;
            settings.insert("save-type".to_owned(), toml::Value::String(token.to_owned()));
        }
        None => {
            if let Some(settings) = root
                .get_mut("game")
                .and_then(toml::Value::as_table_mut)
                .and_then(|games| games.get_mut(rom_sha256))
                .and_then(toml::Value::as_table_mut)
                .and_then(|game| game.get_mut("settings"))
                .and_then(toml::Value::as_table_mut)
            {
                settings.remove("save-type");
            }
        }
    }
    let rendered = toml::to_string_pretty(&root).expect("serialize fn64.toml");
    write_atomic(&path, &rendered)
}

/// User-configured per-game display title and genre overrides from
/// `[game.<rom_sha256>]` in `<config_dir>/fn64.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameLibraryMetadata {
    pub title: Option<String>,
    pub genre: Option<String>,
}

fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Load all persisted per-game title and genre overrides from `[game.<sha256>]`
/// in `<config_dir>/fn64.toml`.
pub fn load_all_game_library_metadata(
    config_dir: Option<&Path>,
) -> std::collections::HashMap<String, GameLibraryMetadata> {
    let mut out = std::collections::HashMap::new();
    let Some(dir) = config_dir
        .map(Path::to_path_buf)
        .or_else(VideoConfig::config_dir)
    else {
        return out;
    };
    let path = dir.join("fn64.toml");
    let Ok(root) = read_preferences(&path) else {
        return out;
    };
    let Some(games) = root.get("game").and_then(toml::Value::as_table) else {
        return out;
    };
    for (sha, entry) in games {
        let Some(table) = entry.as_table() else {
            continue;
        };
        let title = table
            .get("title")
            .and_then(toml::Value::as_str)
            .and_then(non_empty_trimmed);
        let genre = table
            .get("genre")
            .and_then(toml::Value::as_str)
            .and_then(non_empty_trimmed);
        if title.is_some() || genre.is_some() {
            out.insert(
                sha.to_ascii_lowercase(),
                GameLibraryMetadata { title, genre },
            );
        }
    }
    out
}

/// Load persisted per-game display title and genre override for one ROM SHA-256.
pub fn load_game_library_metadata(
    config_dir: Option<&Path>,
    rom_sha256: &str,
) -> GameLibraryMetadata {
    if !fn64_boot_harness::is_valid_sha256_hex(rom_sha256) {
        return GameLibraryMetadata::default();
    }
    load_all_game_library_metadata(config_dir)
        .remove(&rom_sha256.to_ascii_lowercase())
        .unwrap_or_default()
}

fn save_game_string_field(
    config_dir: Option<&Path>,
    rom_sha256: &str,
    field: &str,
    value: Option<&str>,
) -> io::Result<()> {
    assert!(
        fn64_boot_harness::is_valid_sha256_hex(rom_sha256),
        "save_game_{field}: invalid ROM SHA-256 {rom_sha256:?}"
    );
    let Some(dir) = config_dir
        .map(Path::to_path_buf)
        .or_else(VideoConfig::config_dir)
    else {
        return Ok(());
    };
    let path = dir.join("fn64.toml");
    let mut root = crate::cli::read_fn64_toml_for_edit(&path)?;
    match value.and_then(non_empty_trimmed) {
        Some(cleaned) => {
            let game_table = root
                .entry("game".to_owned())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "expected table at [game]")
                })?;
            let per_game = game_table
                .entry(rom_sha256.to_owned())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("expected table at [game.{rom_sha256}]"),
                    )
                })?;
            per_game.insert(field.to_owned(), toml::Value::String(cleaned));
        }
        None => {
            if let Some(per_game) = root
                .get_mut("game")
                .and_then(toml::Value::as_table_mut)
                .and_then(|games| games.get_mut(rom_sha256))
                .and_then(toml::Value::as_table_mut)
            {
                per_game.remove(field);
            }
        }
    }
    let rendered = toml::to_string_pretty(&root).expect("serialize fn64.toml");
    write_atomic(&path, &rendered)
}

/// Persist or clear `[game.<rom_sha256>] title` in `<config_dir>/fn64.toml`.
pub fn save_game_title(
    config_dir: Option<&Path>,
    rom_sha256: &str,
    title: Option<&str>,
) -> io::Result<()> {
    save_game_string_field(config_dir, rom_sha256, "title", title)
}

/// Persist or clear `[game.<rom_sha256>] genre` in `<config_dir>/fn64.toml`.
pub fn save_game_genre(
    config_dir: Option<&Path>,
    rom_sha256: &str,
    genre: Option<&str>,
) -> io::Result<()> {
    save_game_string_field(config_dir, rom_sha256, "genre", genre)
}

pub(crate) fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    crate::save_file::write_atomic(path, text.as_bytes())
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
        assert_eq!(CameraAspect::Ultrawide.window_size(900, 3440), (2100, 900));
        assert_eq!(CameraAspect::Ultrawide.window_size(900, 1400), (1400, 600));
    }

    #[test]
    fn camera_aspect_ultrawide_roundtrips_toml_and_frame_shape() {
        let mut cfg = VideoConfig {
            field_camera: CameraAspect::Ultrawide,
            game_cameras: BTreeMap::from([("test-game".into(), CameraAspect::Ultrawide)]),
            ..VideoConfig::default()
        };
        assert_eq!(cfg.frame_shape(), FrameShape::Ultrawide);
        let text = toml::to_string_pretty(&cfg).expect("serializes");
        assert!(text.contains("\"ultrawide\""), "{text}");
        let back: VideoConfig = toml::from_str(&text).expect("deserializes");
        assert_eq!(
            back.game_cameras.get("test-game"),
            Some(&CameraAspect::Ultrawide)
        );
        cfg.field_camera = CameraAspect::Original;
        assert_eq!(cfg.frame_shape(), FrameShape::Original);
    }

    #[test]
    fn default_crops_right_edge_overscan_strip() {
        assert_eq!(VideoConfig::default().overscan, DEFAULT_OVERSCAN);
        assert_eq!(VideoConfig::default().overscan, 4);
        assert!(!VideoConfig::default().zoom_fill);
    }

    #[test]
    fn crop_profile_keeps_session_overrides_out_of_saves() {
        let dir = tempfile::tempdir().unwrap();
        let mut video = VideoConfig::load_in(Some(dir.path()), None);
        video.set_solo_screen_crop(SoloScreenCrop::QuadP3);
        video.crop_inset_px = 2;
        video.solo_screen_crop_override = Some(SoloScreenCrop::Split2pLeft);
        video.crop_inset_px_override = Some(8);
        video.save();
        let back = VideoConfig::load_in(Some(dir.path()), None);
        assert_eq!(back.effective_solo_screen_crop(), SoloScreenCrop::QuadP3);
        assert_eq!(back.crop_settings().inset_px, 2);
    }

    #[test]
    fn roundtrips_through_toml() {
        let c = VideoConfig {
            overscan: 4,
            solo_screen_crop: SoloScreenCrop::Off,
            crop_inset_px: 0,
            solo_screen_crop_explicit: false,
            solo_screen_crop_override: None,
            crop_inset_px_override: None,
            auto_crop: Default::default(),
            previous_crop: None,
            saved_overscan: None,
            zoom_fill: true,
            widescreen_mode: WidescreenMode::Ultra21x9,
            widescreen_mode_override: Some(WidescreenMode::Wide16x9),
            display_filter: DisplayFilter::Smooth,
            hud: true,
            hud_override: Some(false),
            instant_replay: true,
            instant_replay_override: None,
            input_overlay: true,
            input_overlay_override: Some(false),
            field_camera: CameraAspect::Original,
            staged_render_scale: 1,
            game_cameras: BTreeMap::from([("test-game".into(), CameraAspect::Widescreen)]),
            game_resolutions: BTreeMap::from([("test-game".into(), RenderResolution::Quadruple)]),
            upscale_style: UpscaleStyle::NativeMatch,
            sprite_filter: SpriteFilter::EdgeSmooth,
            anisotropic_filtering: AnisotropicFiltering::X16,
            texture_filter: TextureFilterMode::Bilinear,
            color_32bit: Color32BitMode::On,
            geometry_precision: GeometryPrecision::HighPrecision,
            msaa: MsaaMode::Off,
            anti_aliasing: AntiAliasing::Fxaa,
            vi_deblur: true,
            crt: CrtMode::ApertureGrille,
            integer_scale: true,
            hdr: HdrMode::Auto,
            remaster_lighting: RemasterLightingMode::Subtle,
            frame_rate: FrameRateTarget::Hz120,
            motion_interpolation: MotionInterpolation::Guarded3d,
            present_mode: PresentModePreference::Mailbox,
            ui_scale: fn64_ui::couch::UiScaleMode::Tv,
            geometry_control: None,
            interpolation_control: None,
            resolution_override: None,
            default_resolution: RenderResolution::Native,
            auto_resolved_scale: ResolvedScale::X2,
            auto_scale_cap: None,
            msaa_explicit: false,
            dynamic_fallback_msaa_off: false,
            upscale_style_override: None,
            sprite_filter_override: None,
            anisotropic_filtering_override: None,
            texture_filter_override: None,
            color_32bit_override: None,
            geometry_precision_override: None,
            msaa_override: None,
            anti_aliasing_override: None,
            vi_deblur_override: None,
            crt_override: None,
            integer_scale_override: None,
            hdr_override: None,
            remaster_lighting_override: None,
            frame_rate_override: None,
            motion_interpolation_override: None,
            present_mode_override: None,
            rom_sha: None,
            persist: true,
            config_dir_override: None,
        };
        let text = toml::to_string_pretty(&c).expect("serializes");
        let back: VideoConfig = toml::from_str(&text).expect("deserializes");
        assert!(!c.hud_visible());
        assert!(back.hud_visible());
        assert!(!c.input_overlay_visible());
        assert!(back.input_overlay_visible());
        assert_eq!(back.overscan, 4);
        assert!(back.zoom_fill);
        assert_eq!(back.display_filter, DisplayFilter::Smooth);
        assert_eq!(back.game_cameras, c.game_cameras);
        assert_eq!(back.game_resolutions, c.game_resolutions);
        assert_eq!(back.upscale_style, UpscaleStyle::NativeMatch);
        assert!(text.contains("upscale_style = \"native-match\""), "{text}");
        assert!(text.contains("\"4x\""), "{text}");
        assert_eq!(back.sprite_filter, SpriteFilter::EdgeSmooth);
        assert_eq!(back.msaa, MsaaMode::Off);
        assert_eq!(back.ui_scale, fn64_ui::couch::UiScaleMode::Tv);
        assert_eq!(back.anti_aliasing, AntiAliasing::Fxaa);
        assert!(back.vi_deblur);
        assert_eq!(back.crt, CrtMode::ApertureGrille);
        assert!(back.integer_scale);
        assert_eq!(back.hdr, HdrMode::Auto);
        assert_eq!(back.remaster_lighting, RemasterLightingMode::Subtle);
        assert_eq!(back.frame_rate, FrameRateTarget::Hz120);
        assert_eq!(back.motion_interpolation, MotionInterpolation::Guarded3d);
        assert_eq!(back.present_mode, PresentModePreference::Mailbox);
        assert!(text.contains("motion_interpolation = \"guarded-3d\""), "{text}");
        // Old configs selecting 120 Hz alone MUST default motion_interpolation to Off!
        let legacy_120: VideoConfig =
            toml::from_str("frame_rate = \"120hz\"\n").expect("legacy 120hz deserializes");
        assert_eq!(legacy_120.frame_rate, FrameRateTarget::Hz120);
        assert_eq!(
            legacy_120.effective_motion_interpolation(),
            MotionInterpolation::Off
        );
        assert_eq!(back.auto_resolved_scale, ResolvedScale::X1);
        assert!(text.contains("sprite_filter = \"edge-smooth\""), "{text}");
        assert!(text.contains("msaa = \"off\""), "{text}");
        assert!(text.contains("anti_aliasing = \"fxaa\""), "{text}");
        assert!(text.contains("vi_deblur = true"), "{text}");
        assert!(text.contains("crt = \"aperture-grille\""), "{text}");
        assert!(text.contains("integer_scale = true"), "{text}");
        assert!(text.contains("hdr = \"auto\""), "{text}");
        assert!(text.contains("remaster_lighting = \"subtle\""), "{text}");
        assert!(text.contains("frame_rate = \"120hz\""), "{text}");
        let legacy: VideoConfig = toml::from_str("[game_resolutions]\ntest-game = \"8x\"\n")
            .expect("legacy 8x config downgrades cleanly to 4x");
        let hz30_cfg: VideoConfig =
            toml::from_str("frame_rate = \"30hz\"\n").expect("30hz deserializes");
        assert_eq!(hz30_cfg.frame_rate, FrameRateTarget::Hz30);
        let hz30_text = toml::to_string_pretty(&hz30_cfg).expect("30hz serializes");
        assert!(hz30_text.contains("frame_rate = \"30hz\""), "{hz30_text}");

        let studio_crt: VideoConfig =
            toml::from_str("crt = \"studio-monitor\"\n").expect("studio-monitor deserializes");
        assert_eq!(studio_crt.crt, CrtMode::StudioMonitor);
        assert_eq!(studio_crt.crt.label(), "Studio Monitor CRT");
        assert_eq!(
            studio_crt.post_process_config().crt,
            fn64_render_wgpu::PresentationCrtMode::StudioMonitor
        );
        let studio_crt_text =
            toml::to_string_pretty(&studio_crt).expect("studio-monitor serializes");
        assert!(
            studio_crt_text.contains("crt = \"studio-monitor\""),
            "{studio_crt_text}"
        );

        let mut toggled = VideoConfig {
            crt_override: Some(CrtMode::Scanlines),
            ..VideoConfig::default()
        };
        assert_eq!(toggled.effective_crt(), CrtMode::Scanlines);
        toggled.set_crt(CrtMode::StudioMonitor);
        assert_eq!(toggled.effective_crt(), CrtMode::StudioMonitor);
        assert_eq!(
            toggled.post_process_config().crt,
            fn64_render_wgpu::PresentationCrtMode::StudioMonitor
        );
        toggled.set_crt(CrtMode::Off);
        assert_eq!(toggled.effective_crt(), CrtMode::Off);
        assert_eq!(
            toggled.post_process_config().crt,
            fn64_render_wgpu::PresentationCrtMode::Off
        );

        // Live frame-rate updates propagate through `interpolation_control` even
        // on unprofiled titles where `geometry_control` is `None`.
        let interp = fn64_render_wgpu::PresentationInterpolationControl::new();
        let mut live_cfg = VideoConfig {
            interpolation_control: Some(interp.clone()),
            ..VideoConfig::default()
        };
        live_cfg.set_frame_rate(FrameRateTarget::Hz30);
        assert_eq!(interp.frame_rate_target(), fn64_render_wgpu::FrameRateTarget::Hz30);
        live_cfg.set_frame_rate(FrameRateTarget::Hz120);
        assert_eq!(interp.frame_rate_target(), fn64_render_wgpu::FrameRateTarget::Hz120);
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
        assert_eq!(VideoConfig::default().anti_aliasing, AntiAliasing::Off);
        assert_eq!(VideoConfig::default().msaa, MsaaMode::X4);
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
        video.set_sprite_filter(SpriteFilter::Smart2d);
        assert_eq!(video.effective_sprite_filter(), SpriteFilter::Smart2d);
        assert_eq!(
            control.sprite_filter(),
            fn64_render_wgpu::PresentationSpriteFilter::Smart2d
        );
        let smart_toml = toml::to_string_pretty(&video).unwrap();
        assert!(smart_toml.contains("sprite_filter = \"smart-2d\""), "{smart_toml}");
        let smart_back: VideoConfig = toml::from_str(&smart_toml).unwrap();
        assert_eq!(smart_back.sprite_filter, SpriteFilter::Smart2d);
        let alias_smart: VideoConfig = toml::from_str("sprite_filter = \"smart2d\"\n").unwrap();
        assert_eq!(alias_smart.sprite_filter, SpriteFilter::Smart2d);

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
    fn instant_replay_persists_only_the_saved_preference() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fn64.toml");
        for enabled in [true, false] {
            let video = VideoConfig {
                instant_replay: enabled,
                instant_replay_override: Some(!enabled),
                ..VideoConfig::default()
            };
            assert_eq!(video.replay_enabled(), !enabled);
            video.save_into_fn64_toml(&path).unwrap();
            let loaded = VideoConfig::load_from_dir(temp.path());
            assert_eq!(loaded.replay_enabled(), enabled);
        }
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
        assert_eq!(video.editable_overscan(), 4);
        video.display_filter = DisplayFilter::Smooth;
        assert_eq!(video.overscan, 0);
        assert_saved(&video, 4);
        video.set_overscan(2);
        assert_eq!(video.overscan, 2);
        assert_eq!(video.editable_overscan(), 2);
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
        assert_eq!(back.anti_aliasing, AntiAliasing::Off);
        assert_eq!(back.remaster_lighting, RemasterLightingMode::Off);
    }

    #[test]
    fn an_unprofiled_rom_keeps_its_own_resolution_across_saves() {
        let [first, second] = ["a", "b"].map(|digit| digit.repeat(64));
        let mut video = VideoConfig {
            rom_sha: Some(first.clone()),
            geometry_control: Some(fn64_render_wgpu::PresentationGeometryControl::default()),
            ..VideoConfig::default()
        };
        video.set_game_resolution(&first, RenderResolution::Quadruple);
        let saved = toml::to_string_pretty(&video).unwrap();
        let mut reloaded: VideoConfig = toml::from_str(&saved).unwrap();
        reloaded.rom_sha = Some(first);
        assert_eq!(reloaded.game_resolution(), RenderResolution::Quadruple);
        reloaded.rom_sha = Some(second);
        assert_eq!(reloaded.game_resolution(), RenderResolution::Native);
    }

    #[test]
    fn a_saved_hud_stays_hidden_at_launch_until_asked_for() {
        let mut video = VideoConfig {
            hud: true,
            ..VideoConfig::default()
        };
        video.start_with_hud_hidden();
        assert!(!video.hud_visible());
        assert!(video.hud);
        video.set_hud(true);
        assert!(video.hud_visible());

        let mut requested = VideoConfig {
            hud_override: Some(true),
            ..VideoConfig::default()
        };
        requested.start_with_hud_hidden();
        assert!(requested.hud_visible());
    }

    #[test]
    fn vi_deblur_runs_exactly_one_mechanism_and_preserves_hd_msaa() {
        // 1) WgpuBackend (`geometry_control = Some`) at native 1x: CPU VI
        //    scanout bypasses blur; WGSL de-blur stays off (no double sharpen).
        let control = fn64_render_wgpu::PresentationGeometryControl::default();
        let mut video = VideoConfig {
            vi_deblur: true,
            geometry_control: Some(control.clone()),
            staged_render_scale: 1,
            ..VideoConfig::default()
        };
        video.apply_resolution();
        assert!(control.vi_deblur());
        assert!(
            !video.post_process_config().vi_deblur,
            "wgpu native 1x must not stack WGSL de-blur on top of CPU VI bypass"
        );

        // 2) Enhanced 2x/4x geometry (with or without geometry_control): WGSL
        //    de-blur stays off so MSAA-resolved edges are never re-sharpened.
        video.staged_render_scale = 2;
        assert!(!video.post_process_config().vi_deblur);
        video.geometry_control = None;
        assert!(
            !video.post_process_config().vi_deblur,
            "2x enhanced fields must skip WGSL VI de-blur to preserve MSAA"
        );

        // 3) Backends without CPU VI bypass (`ReferenceBackend` / `--demo`) at
        //    native 1x: WGSL de-blur runs as the sole de-blur mechanism.
        video.staged_render_scale = 1;
        assert!(
            video.post_process_config().vi_deblur,
            "native 1x field without CPU VI bypass must enable WGSL VI de-blur"
        );
    }

    #[test]
    fn auto_resolution_and_present_mode_roundtrip_without_persisting_resolved_scale_or_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fn64.toml");
        fs::write(&path, "[audio]\nvolume = 0.75\n").unwrap();
        let sha = "e".repeat(64);
        let control = fn64_render_wgpu::PresentationGeometryControl::default();
        let mut video = VideoConfig {
            rom_sha: Some(sha.clone()),
            config_dir_override: Some(dir.path().to_path_buf()),
            geometry_control: Some(control.clone()),
            present_mode: PresentModePreference::Fifo,
            present_mode_override: Some(PresentModePreference::Mailbox),
            ..VideoConfig::default()
        };
        video.set_game_resolution(&sha, RenderResolution::Auto);
        video.set_auto_resolved_scale(ResolvedScale::X4);
        assert_eq!(video.game_resolution(), RenderResolution::Auto);
        assert_eq!(video.effective_scale(), ResolvedScale::X4);
        assert_eq!(video.effective_scale_factor(), 4);
        assert_eq!(video.effective_present_mode(), PresentModePreference::Mailbox);

        video.save();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("render-scale = \"auto\""), "{text}");
        assert!(text.contains("present-mode = \"fifo\""), "{text}");
        assert!(text.contains("volume = 0.75"), "unrelated [audio] preserved:\n{text}");

        let mut reloaded = VideoConfig::load_in(Some(dir.path()), None);
        reloaded.rom_sha = Some(sha);
        assert_eq!(reloaded.game_resolution(), RenderResolution::Auto);
        assert_eq!(reloaded.effective_present_mode(), PresentModePreference::Fifo);
        assert_eq!(reloaded.auto_resolved_scale, ResolvedScale::X1);
    }

    #[test]
    fn core_hd_fidelity_trio_defaults_auto_32bit_toml_and_live_propagation() {
        let dir = tempfile::tempdir().unwrap();
        let control = fn64_render_wgpu::PresentationGeometryControl::default();
        let mut video = VideoConfig {
            config_dir_override: Some(dir.path().to_path_buf()),
            geometry_control: Some(control.clone()),
            ..VideoConfig::default()
        };

        assert_eq!(
            video.effective_anisotropic_filtering(),
            AnisotropicFiltering::Off
        );
        assert_eq!(video.effective_texture_filter(), TextureFilterMode::Authentic);
        assert_eq!(video.effective_color_32bit_mode(), Color32BitMode::Auto);
        assert_eq!(
            video.effective_geometry_precision(),
            GeometryPrecision::Standard
        );

        // Default Auto enables 32-bit color & debanding at 2x/4x HD and keeps
        // authentic 16-bit VI dither at 1x native.
        video.resolution_override = Some(RenderResolution::Quadruple);
        video.staged_render_scale = 4;
        video.apply_resolution();
        assert!(video.effective_color_32bit_for_geometry());
        assert!(video.effective_color_32bit_for_post());
        assert!(control.color_32bit());
        assert!(video.post_process_config().deband);

        video.resolution_override = Some(RenderResolution::Native);
        video.staged_render_scale = 1;
        video.apply_resolution();
        assert!(!video.effective_color_32bit_for_geometry());
        assert!(!video.effective_color_32bit_for_post());
        assert!(!control.color_32bit());
        assert!(!video.post_process_config().deband);

        // Explicit Off disables 32-bit color even at 4x HD; explicit On forces it at 1x.
        video.resolution_override = Some(RenderResolution::Quadruple);
        video.staged_render_scale = 4;
        video.set_color_32bit(Color32BitMode::Off);
        assert!(!video.effective_color_32bit_for_geometry());
        assert!(!video.effective_color_32bit_for_post());
        assert!(!control.color_32bit());
        assert!(!video.post_process_config().deband);

        // Explicit user overrides in fn64.toml (`color-32bit = "off"`, `overscan = 0`)
        // remain strictly honored over the new defaults.
        fs::write(
            dir.path().join("fn64.toml"),
            "[video]\ncolor-32bit = \"off\"\noverscan = 0\n",
        )
        .unwrap();
        let explicit_off = VideoConfig::load_in(Some(dir.path()), None);
        assert_eq!(explicit_off.color_32bit, Color32BitMode::Off);
        assert_eq!(explicit_off.overscan, 0);

        video.resolution_override = Some(RenderResolution::Native);
        video.staged_render_scale = 1;
        video.set_color_32bit(Color32BitMode::On);
        assert!(control.color_32bit());
        assert!(video.post_process_config().deband);

        // Live runtime toggles propagate immediately to PresentationGeometryControl.
        video.set_anisotropic_filtering(AnisotropicFiltering::X16);
        assert_eq!(
            control.anisotropy(),
            fn64_render_wgpu::PresentationAnisotropy::X16
        );
        video.set_texture_filter(TextureFilterMode::Bilinear);
        assert_eq!(
            control.texture_filter(),
            fn64_render_wgpu::PresentationTextureFilter::Bilinear
        );
        video.set_geometry_precision(GeometryPrecision::HighPrecision);
        assert_eq!(
            control.geometry_precision(),
            fn64_render_wgpu::PresentationGeometryPrecision::FloatVertex32BitZ
        );

        // Save and reload via fn64.toml.
        video.save();
        let reloaded = VideoConfig::load_in(Some(dir.path()), None);
        assert_eq!(reloaded.anisotropic_filtering, AnisotropicFiltering::X16);
        assert_eq!(reloaded.texture_filter, TextureFilterMode::Bilinear);
        assert_eq!(reloaded.color_32bit, Color32BitMode::On);
        assert_eq!(reloaded.geometry_precision, GeometryPrecision::HighPrecision);
    }

    #[test]
    fn widescreen_mode_propagates_to_geometry_control_and_roundtrips_fn64_toml() {
        let dir = tempfile::tempdir().unwrap();
        let control = fn64_render_wgpu::PresentationGeometryControl::default();
        let mut video = VideoConfig {
            config_dir_override: Some(dir.path().to_path_buf()),
            geometry_control: Some(control.clone()),
            ..VideoConfig::default()
        };
        assert_eq!(video.effective_widescreen_mode(), WidescreenMode::Classic);
        assert_eq!(video.effective_scale(), ResolvedScale::X1);

        // Live switching 4:3 -> 16:9 -> 21:9 -> 4:3 promotes native 1x to 2x while
        // widened and restores 1x cleanly on Classic without altering saved resolution.
        video.set_widescreen_mode(WidescreenMode::Wide16x9);
        assert_eq!(
            control.widescreen_mode(),
            fn64_render_wgpu::PresentationWidescreenMode::Wide16x9
        );
        assert_eq!(video.effective_scale(), ResolvedScale::X2);

        video.set_widescreen_mode(WidescreenMode::Ultra21x9);
        assert_eq!(
            control.widescreen_mode(),
            fn64_render_wgpu::PresentationWidescreenMode::Ultra21x9
        );
        assert_eq!(video.effective_scale(), ResolvedScale::X2);

        video.save();
        let reloaded = VideoConfig::load_in(Some(dir.path()), None);
        assert_eq!(reloaded.effective_widescreen_mode(), WidescreenMode::Ultra21x9);

        video.set_widescreen_mode(WidescreenMode::Classic);
        assert_eq!(
            control.widescreen_mode(),
            fn64_render_wgpu::PresentationWidescreenMode::Classic
        );
        assert_eq!(video.effective_scale(), ResolvedScale::X1);
    }

    #[test]
    fn widescreen_mode_guards_per_title_profiles_and_suppresses_motion_interpolation() {
        let control = fn64_render_wgpu::PresentationGeometryControl::default();
        control.set_motion_capture_enabled(true);
        let mut video = VideoConfig {
            geometry_control: Some(control.clone()),
            widescreen_mode: WidescreenMode::Wide16x9,
            widescreen_mode_override: Some(WidescreenMode::Ultra21x9),
            motion_interpolation: MotionInterpolation::Guarded3d,
            ..VideoConfig::default()
        };

        // Per-title widescreen profile MUST force Classic so projection is never double-widened.
        assert_eq!(
            video.effective_widescreen_mode_for_profile(true),
            WidescreenMode::Classic
        );
        assert_eq!(
            video.effective_widescreen_mode_for_profile(false),
            WidescreenMode::Ultra21x9
        );

        // Widened presentation suppresses 120 Hz motion interpolation to prevent endpoint width mismatch.
        assert_eq!(
            video.effective_motion_interpolation(),
            MotionInterpolation::Off
        );
        video.set_widescreen_mode(WidescreenMode::Wide16x9);
        assert!(!control.motion_capture_enabled());
        assert_eq!(
            video.effective_motion_interpolation(),
            MotionInterpolation::Off
        );

        // Returning to Classic restores the saved motion interpolation preference cleanly.
        video.set_widescreen_mode(WidescreenMode::Classic);
        assert_eq!(
            video.effective_motion_interpolation(),
            MotionInterpolation::Guarded3d
        );
    }

    #[test]
    fn enhancements_follow_live_renderer_and_match_locks() {
        use fn64_ui::couch::{HudUpscaleMode, WidescreenMode as UiMode};
        let mut video = VideoConfig::default();
        let native = video.enhancements_state_with_widescreen(false, false);
        assert!(native.widescreen.is_unavailable());
        assert!(native.anisotropic_16x_availability.is_unavailable());
        assert!(native.float_precision_availability.is_unavailable());
        assert!(native.hud_upscale_availability.is_unavailable());
        assert!(native.smooth_motion_availability.is_unavailable());
        assert!(native.deband_32bit_availability.is_available());
        assert!(native.remaster_lighting_availability.is_available());
        assert!(native.studio_monitor_crt_availability.is_available());

        let control = fn64_render_wgpu::PresentationGeometryControl::default();
        video.geometry_control = Some(control.clone());
        video.field_camera = CameraAspect::Widescreen;
        video.set_widescreen_mode(WidescreenMode::Ultra21x9);
        video.set_anisotropic_filtering(AnisotropicFiltering::X16);
        video.set_color_32bit(Color32BitMode::On);
        video.set_geometry_precision(GeometryPrecision::HighPrecision);
        video.set_remaster_lighting(RemasterLightingMode::Subtle);
        video.set_crt(CrtMode::ApertureGrille);
        let profiled = video.enhancements_state_with_widescreen(true, false);
        assert_eq!(profiled.widescreen_mode, UiMode::Wide16x9);
        assert!(!profiled.studio_monitor_crt);
        video.set_crt(CrtMode::StudioMonitor);
        let live = video.enhancements_state_with_widescreen(false, false);
        assert!(live.widescreen.is_available());
        assert_eq!(live.widescreen_mode, UiMode::Ultra21x9);
        assert!(live.anisotropic_16x && live.anisotropic_16x_availability.is_available());
        assert!(live.float_precision && live.float_precision_availability.is_available());
        assert!(live.remaster_lighting && live.deband_32bit && live.studio_monitor_crt);
        assert!(live.hud_upscale_availability.is_available());
        assert_eq!(
            control.widescreen_mode(),
            fn64_render_wgpu::PresentationWidescreenMode::Ultra21x9
        );
        assert_eq!(
            control.anisotropy(),
            fn64_render_wgpu::PresentationAnisotropy::X16
        );
        assert!(control.color_32bit());
        assert!(video.post_process_config().deband);

        let online = video.enhancements_state_with_widescreen(false, true);
        assert!(online.widescreen.is_locked_in_match());
        assert!(online.smooth_motion_availability.is_locked_in_match());
        assert!(online.solo_screen_crop_availability.is_available());
        assert!(online.hud_upscale_availability.is_available());
        assert!(online.studio_monitor_crt_availability.is_available());

        for (mode, expected_filter) in [
            (HudUpscaleMode::Original, SpriteFilter::Off),
            (HudUpscaleMode::Sharp, SpriteFilter::Smooth),
            (HudUpscaleMode::Smart2D, SpriteFilter::Smart2d),
        ] {
            video.set_hud_upscale(mode);
            assert_eq!(video.effective_sprite_filter(), expected_filter);
            assert_eq!(video.hud_upscale_mode(), mode);
            assert_eq!(control.sprite_filter(), expected_filter.presentation());
        }
    }

    #[test]
    fn interactive_player_defaults_enable_auto_hd_and_online_solo_screen_without_clobbering_explicit_overrides() {
        // Default VideoConfig stays deterministic 1x Native for headless/tests.
        let mut video = VideoConfig::default();
        assert_eq!(video.game_resolution(), RenderResolution::Native);
        assert_eq!(video.effective_solo_screen_crop(), SoloScreenCrop::Off);

        // Interactive desktop play promotes unconfigured resolution to Auto HD and
        // enables Solo Screen Auto in online rooms.
        video.apply_interactive_player_defaults(true);
        assert_eq!(video.game_resolution(), RenderResolution::Auto);
        assert_eq!(video.effective_solo_screen_crop(), SoloScreenCrop::Auto);

        // Offline interactive play enables Auto HD without forcing Solo Screen Auto.
        let mut offline = VideoConfig::default();
        offline.apply_interactive_player_defaults(false);
        assert_eq!(offline.game_resolution(), RenderResolution::Auto);
        assert_eq!(offline.effective_solo_screen_crop(), SoloScreenCrop::Off);

        // Explicit per-game resolution and explicit Solo Screen Off survive.
        let sha = "a".repeat(64);
        let mut explicit = VideoConfig {
            rom_sha: Some(sha.clone()),
            persist: false,
            ..VideoConfig::default()
        };
        explicit.set_game_resolution(&sha, RenderResolution::Native);
        explicit.set_solo_screen_crop(SoloScreenCrop::Off);
        explicit.apply_interactive_player_defaults(true);
        assert_eq!(explicit.game_resolution(), RenderResolution::Native);
        assert_eq!(explicit.effective_solo_screen_crop(), SoloScreenCrop::Off);
    }

    #[test]
    fn per_game_save_chip_persists_and_clears_back_to_auto_in_fn64_toml() {
        use fn64_ui::couch::SaveChipChoice;

        let dir = tempfile::tempdir().unwrap();
        let sha = "b".repeat(64);
        assert_eq!(
            load_game_save_type(Some(dir.path()), &sha),
            SaveChipChoice::Auto
        );

        save_game_save_type(Some(dir.path()), &sha, SaveChipChoice::FlashRam).unwrap();
        assert_eq!(
            load_game_save_type(Some(dir.path()), &sha),
            SaveChipChoice::FlashRam
        );
        let text = fs::read_to_string(dir.path().join("fn64.toml")).unwrap();
        assert!(text.contains("save-type = \"flash\""), "{text}");

        save_game_save_type(Some(dir.path()), &sha, SaveChipChoice::Auto).unwrap();
        assert_eq!(
            load_game_save_type(Some(dir.path()), &sha),
            SaveChipChoice::Auto
        );
        let cleared = fs::read_to_string(dir.path().join("fn64.toml")).unwrap();
        assert!(!cleared.contains("save-type"), "{cleared}");
    }

    #[test]
    fn per_game_title_and_genre_persist_and_reset_in_fn64_toml() {
        let dir = tempfile::tempdir().unwrap();
        let sha = "b".repeat(64);
        assert_eq!(
            load_game_library_metadata(Some(dir.path()), &sha),
            GameLibraryMetadata::default()
        );

        save_game_title(Some(dir.path()), &sha, Some("  Lantern Drift  ")).unwrap();
        save_game_genre(Some(dir.path()), &sha, Some("Racing")).unwrap();
        let loaded = load_game_library_metadata(Some(dir.path()), &sha);
        assert_eq!(loaded.title.as_deref(), Some("Lantern Drift"));
        assert_eq!(loaded.genre.as_deref(), Some("Racing"));

        let toml_text = fs::read_to_string(dir.path().join("fn64.toml")).unwrap();
        let parsed: crate::cli::FileConfig = toml::from_str(&toml_text).unwrap();
        let game_cfg = parsed.game.get(&sha).expect("parsed [game.<sha>]");
        assert_eq!(game_cfg.title.as_deref(), Some("Lantern Drift"));
        assert_eq!(game_cfg.genre.as_deref(), Some("Racing"));

        save_game_title(Some(dir.path()), &sha, None).unwrap();
        save_game_genre(Some(dir.path()), &sha, Some("   ")).unwrap();
        assert_eq!(
            load_game_library_metadata(Some(dir.path()), &sha),
            GameLibraryMetadata::default()
        );
    }

    #[test]
    fn default_aa_hygiene_never_stacks_msaa_and_fxaa() {
        let defaults = VideoConfig::default();
        assert_eq!(defaults.msaa, MsaaMode::X4);
        assert_eq!(defaults.anti_aliasing, AntiAliasing::Off);
        assert_eq!(
            defaults.post_process_config().anti_aliasing,
            fn64_render_wgpu::PresentationAntiAliasing::Off
        );
    }

    #[test]
    fn dynamic_fallback_caps_auto_scale_and_msaa_without_clobbering_explicit_overrides() {
        let sha = "c".repeat(64);
        let control = fn64_render_wgpu::PresentationGeometryControl::default();

        // 1. Unconfigured Instant Play dynamic fallback caps Auto 4x -> 2x and MSAA -> Off.
        let mut fallback = VideoConfig {
            rom_sha: Some(sha.clone()),
            geometry_control: Some(control.clone()),
            persist: false,
            ..VideoConfig::default()
        };
        fallback.apply_interactive_player_defaults_for_engine(false, true);
        fallback.set_auto_resolved_scale(ResolvedScale::X4);
        assert_eq!(fallback.game_resolution(), RenderResolution::Auto);
        assert_eq!(fallback.effective_scale(), ResolvedScale::X2);
        assert_eq!(fallback.effective_msaa(), MsaaMode::Off);
        assert_eq!(control.msaa(), fn64_render_wgpu::PresentationMsaa::Off);
        // Persisted default stays untouched (4x MSAA for native runs).
        let saved: VideoConfig = toml::from_str(&fallback.saved_toml()).unwrap();
        assert_eq!(saved.msaa, MsaaMode::X4);

        // 2. Native interactive play keeps full Auto 4x and 4x MSAA.
        let mut native = VideoConfig {
            rom_sha: Some(sha.clone()),
            persist: false,
            ..VideoConfig::default()
        };
        native.apply_interactive_player_defaults_for_engine(false, false);
        native.set_auto_resolved_scale(ResolvedScale::X4);
        assert_eq!(native.effective_scale(), ResolvedScale::X4);
        assert_eq!(native.effective_msaa(), MsaaMode::X4);

        // 3. Explicit per-game resolution and explicit MSAA override survive dynamic fallback.
        let mut explicit = VideoConfig {
            rom_sha: Some(sha.clone()),
            persist: false,
            ..VideoConfig::default()
        };
        explicit.set_game_resolution(&sha, RenderResolution::Quadruple);
        explicit.set_msaa(MsaaMode::X4);
        explicit.apply_interactive_player_defaults_for_engine(false, true);
        assert_eq!(explicit.effective_scale(), ResolvedScale::X4);
        assert_eq!(explicit.effective_msaa(), MsaaMode::X4);

        // 4. Explicit CLI overrides survive dynamic fallback.
        let mut cli_override = VideoConfig {
            rom_sha: Some(sha),
            resolution_override: Some(RenderResolution::Auto),
            msaa_override: Some(MsaaMode::X4),
            persist: false,
            ..VideoConfig::default()
        };
        cli_override.apply_interactive_player_defaults_for_engine(false, true);
        cli_override.set_auto_resolved_scale(ResolvedScale::X4);
        assert_eq!(cli_override.effective_scale(), ResolvedScale::X4);
        assert_eq!(cli_override.effective_msaa(), MsaaMode::X4);
    }

    #[test]
    fn ui_scale_defaults_to_couch_persists_across_restarts_and_accepts_legacy_aliases() {
        use fn64_ui::couch::UiScaleMode;

        assert_eq!(VideoConfig::default().ui_scale, UiScaleMode::Couch);

        let dir = tempfile::tempdir().unwrap();
        for mode in UiScaleMode::ALL {
            let mut config = VideoConfig {
                config_dir_override: Some(dir.path().to_path_buf()),
                ..VideoConfig::default()
            };
            config.ui_scale = mode;
            config.save();

            let reloaded = VideoConfig::load_in(Some(dir.path()), None);
            assert_eq!(
                reloaded.ui_scale, mode,
                "ui_scale {mode:?} must survive save/reload via fn64.toml"
            );
        }

        // Legacy Desktop -> Compact and CouchTv -> Tv values deserialize cleanly
        // from both fn64.toml ([video] ui-scale) and legacy video.toml.
        for (raw, expected) in [
            ("Desktop", UiScaleMode::Compact),
            ("desktop", UiScaleMode::Compact),
            ("compact", UiScaleMode::Compact),
            ("couch", UiScaleMode::Couch),
            ("Couch", UiScaleMode::Couch),
            ("CouchTv", UiScaleMode::Tv),
            ("couch-tv", UiScaleMode::Tv),
            ("couch_tv", UiScaleMode::Tv),
            ("tv", UiScaleMode::Tv),
        ] {
            let fn64_toml = dir.path().join("fn64.toml");
            fs::write(&fn64_toml, format!("[video]\nui-scale = \"{raw}\"\n")).unwrap();
            let loaded = VideoConfig::load_in(Some(dir.path()), None);
            assert_eq!(
                loaded.ui_scale, expected,
                "fn64.toml ui-scale = {raw:?} should deserialize to {expected:?}"
            );
            fs::remove_file(&fn64_toml).unwrap();

            let legacy_toml = dir.path().join("video.toml");
            fs::write(&legacy_toml, format!("ui_scale = \"{raw}\"\n")).unwrap();
            let loaded_legacy = VideoConfig::load_in(Some(dir.path()), None);
            assert_eq!(
                loaded_legacy.ui_scale, expected,
                "legacy video.toml ui_scale = {raw:?} should deserialize to {expected:?}"
            );
            fs::remove_file(&legacy_toml).unwrap();
        }
    }
}

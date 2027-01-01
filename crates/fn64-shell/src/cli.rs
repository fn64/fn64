//! fn64's ONE configuration surface: a clap CLI, an optional `fn64.toml`, and
//! a typed [`Knobs`] struct resolved exactly once in `main`.
//!
//! Before this module the shell had no argument parser at all -- its only flag
//! was a hand-rolled `--demo` scan of `std::env::args()` -- and every setting
//! arrived as a bare `std::env::var("FN64_...")` read scattered across the
//! boot path. A player had no way to discover what was settable (there was no
//! `--help`), no way to persist a choice (there was no config file), and no
//! way to see what a run had actually resolved to. `docs/knobs.toml` counted
//! 18 `user`-class names; not one of them was reachable except by exporting an
//! environment variable someone had to already know the name of.
//!
//! ## Precedence
//!
//! Highest wins:
//!
//! 1. **CLI flag** -- `--render reference`.
//! 2. **`fn64.toml`** -- `--config <path>` if given, else the first that
//!    exists of: `fn64.toml` next to the shard root, `$XDG_CONFIG_HOME/fn64/
//!    fn64.toml`, `dirs::config_dir()/fn64/fn64.toml` (the same platform
//!    config directory `input_map.rs` and `video_config.rs` already use).
//! 3. **`FN64_*` environment variable** -- a COMPATIBILITY layer, kept for one
//!    release so existing scripts and gate harnesses keep working. New code
//!    must not add names here.
//! 4. **The struct default** -- what [`Knobs::default`] says.
//!
//! ## Why the env lookup is a closure
//!
//! [`Knobs::resolve`] takes `env: impl Fn(&str) -> Option<String>` rather than
//! calling `std::env::var` itself. The process environment is global mutable
//! state: a test that sets `FN64_RENDER` to check precedence races every other
//! test in the same binary (see `stack.rs`'s
//! `the_hud_opens_at_startup_only_when_explicitly_asked`, which has to
//! serialize every case into one test and restore the old value by hand to
//! stay sound). With the lookup injected, the precedence tests below assert
//! the real resolution order while touching nothing outside their own stack
//! frame. `main` passes [`process_env`] (and [`process_env_os`] for paths that
//! need not be UTF-8), the only sites in this crate permitted to read the
//! environment.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use crate::aot_policy::BesideGame;
use crate::audio_config::LatencyPreset;
use crate::netplay::{NetplayCliRaw, NetplayConfig, NetplayConfigError};
use crate::video_config::{
    AnisotropicFiltering, AntiAliasing, CameraAspect, Color32BitMode, CrtMode, DisplayFilter,
    FrameRateTarget, GeometryPrecision, HdrMode, MotionInterpolation, MsaaMode,
    PresentModePreference, RemasterLightingMode, RenderResolution, SpriteFilter,
    TextureFilterMode, UpscaleStyle, WidescreenMode,
};
use clap::Parser;

mod config_parse;
mod preferences;
mod tools;
pub use config_parse::{format_ignored_keys_warning, parse_file_config};
pub use preferences::play_args;
use preferences::{art_url, switch, Preset};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum HomeAction {
    #[default]
    ColdBoot,
    QuickLaunch,
    ManageSaves,
}

/// Lab-only measurement controls. Ordinary launches always record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum PerfProbe {
    Off,
    ClockOnly,
}

/// The one thing in this crate allowed to read the process environment.
///
/// Everything else takes a resolved [`Knobs`]. `scripts/lint-hot-path-env.py`
/// is what keeps that true as the crate grows.
pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// [`process_env`] without the UTF-8 requirement, for path-valued variables.
pub fn process_env_os(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldReplayPaths {
    pub input: PathBuf,
    pub output: PathBuf,
}

/// Two headless/alternate launch modes resolved at once. Clap rejects the
/// flag spellings; this catches the same pairs when either side came from
/// `fn64.toml` or an `FN64_*` variable, which would otherwise be settled by
/// whichever mode the entrypoint happens to check first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchConflict {
    PlayScriptWithoutRom,
    PlayScriptWith(&'static str),
    FieldReplayWith(&'static str),
    CaptureWithDemo,
    CaptureWithInputProbe,
    NetplayWith(&'static str),
    MemoryRulesWith(&'static str),
    RecordAndReplayFlight,
    ExportVideoWithoutReplayFlight,
    ExportVideoOptionWithoutExportVideo(&'static str),
    ExportVideoWith(&'static str),
    PatchWithoutRom,
    PatchWith(&'static str),
    ModProfileWithoutRom,
    ModProfileWith(&'static str),
    ApprovedModReceiptWithoutProfile,
    InvalidApprovedModReceipt,
}

impl std::fmt::Display for LaunchConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let other = match self {
            Self::PlayScriptWithoutRom => {
                return write!(f, "--play-script <PATH> requires --rom <PATH>");
            }
            Self::PlayScriptWith(flag) => {
                return write!(f, "--play-script cannot be combined with {flag}");
            }
            Self::FieldReplayWith(flag) => {
                return write!(f, "--field-replay cannot be combined with {flag}")
            }
            Self::CaptureWithDemo => "--demo",
            Self::CaptureWithInputProbe => "--input-probe (FN64_INPUT_PROBE / input-probe)",
            Self::NetplayWith(other) => {
                return write!(f, "--netplay-* cannot be combined with {other}")
            }
            Self::MemoryRulesWith(other) => {
                return write!(
                    f,
                    "--memory-rules is offline-only and cannot be combined with {other}"
                )
            }
            Self::RecordAndReplayFlight => {
                return write!(
                    f,
                    "--record-flight and --replay-flight cannot both be active in the same session"
                );
            }
            Self::ExportVideoWithoutReplayFlight => {
                return write!(
                    f,
                    "--export-video requires --replay-flight <BUNDLE> to drive offline replay"
                );
            }
            Self::ExportVideoOptionWithoutExportVideo(opt) => {
                return write!(f, "{opt} requires --export-video <PATH>");
            }
            Self::ExportVideoWith(other) => {
                return write!(f, "--export-video cannot be combined with {other}");
            }
            Self::PatchWithoutRom => {
                return write!(f, "--patch <PATH> requires --rom <PATH>");
            }
            Self::PatchWith(other) => {
                return write!(f, "--patch cannot be combined with {other}");
            }
            Self::ModProfileWithoutRom => {
                return write!(f, "--mod-profile <PATH> requires --rom <PATH>");
            }
            Self::ModProfileWith(other) => {
                return write!(
                    f,
                    "--mod-profile is offline-only and cannot be combined with {other}"
                );
            }
            Self::ApprovedModReceiptWithoutProfile => {
                return write!(f, "--approved-mod-receipt requires --mod-profile <PATH>");
            }
            Self::InvalidApprovedModReceipt => {
                return write!(
                    f,
                    "--approved-mod-receipt must be a 64-character lowercase hex SHA-256"
                );
            }
        };
        #[cfg(not(any(fn64_game_linked, test)))]
        return write!(f, "Linked field capture cannot be combined with {other}");
        #[cfg(any(fn64_game_linked, test))]
        write!(
            f,
            "--frame-capture-dir (FN64_FRAME_CAPTURE_DIR / frame-capture-dir) cannot be \
             combined with {other}; each selects a different launch mode"
        )
    }
}

/// Which recompiler lane executes guest CPU code.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecompLane {
    /// `fn64-cpu-runtime`: the pure-Rust whole-ROM recompiler.
    Rs,
    /// N64Recomp-emitted C bodies compiled by `build.rs`.
    #[default]
    C,
}

impl RecompLane {
    /// The spelling this lane answers to on the command line, in `fn64.toml`,
    /// and in `FN64_RECOMP`. One function so the three surfaces cannot drift.
    pub fn as_str(self) -> &'static str {
        match self {
            RecompLane::Rs => "rs",
            RecompLane::C => "c",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rs" => Some(RecompLane::Rs),
            "c" => Some(RecompLane::C),
            _ => None,
        }
    }
}

/// Which render backend draws the frame.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RenderBackendKind {
    /// The pure-Rust wgpu backend (the all-Rust stack's GPU half).
    Wgpu,
    /// The software `ReferenceBackend` -- fn64's CI oracle, and the default
    /// for a linked build (see [`DEFAULT_RENDER_BACKEND`]).
    #[default]
    Reference,
    /// The RT64 static backend. Requires the `rt64` Cargo feature.
    Rt64,
}

impl RenderBackendKind {
    /// The spelling this backend answers to everywhere. `boot()` compares the
    /// RESOLVED backend against this, and `stack.rs` prints it verbatim.
    pub fn as_str(self) -> &'static str {
        match self {
            RenderBackendKind::Wgpu => "wgpu",
            RenderBackendKind::Reference => "reference",
            RenderBackendKind::Rt64 => "rt64",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "wgpu" => Some(RenderBackendKind::Wgpu),
            "reference" => Some(RenderBackendKind::Reference),
            "rt64" => Some(RenderBackendKind::Rt64),
            _ => None,
        }
    }
}

/// fn64: play a recompiled Nintendo 64 game in a window.
///
/// Settings resolve in this order, highest first: a flag below, then
/// `fn64.toml`, then the matching `FN64_*` environment variable (kept for one
/// release for existing scripts), then the built-in default. `--print-config`
/// dumps what a run actually resolved to, in `fn64.toml` form.
#[derive(Debug, Default, Parser)]
#[command(name = "fn64", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<tools::Command>,
    /// Print a machine-readable result for a tool command.
    #[arg(long, global = true)]
    pub json: bool,

    #[arg(long, hide = true)]
    pub standalone: bool,
    /// Start the game in borderless fullscreen.
    #[arg(long)]
    pub fullscreen: bool,
    /// Apply a playback preset before explicit flags.
    #[arg(long)]
    pub preset: Option<Preset>,
    /// Write portable playback defaults and exit.
    #[arg(long, value_name = "PATH")]
    pub export_config: Option<PathBuf>,
    /// Master volume as a percentage.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=100))]
    pub volume: Option<u8>,
    /// Mute audio while keeping audio processing enabled.
    #[arg(long, num_args = 0..=1, default_missing_value = "on", value_parser = switch)]
    pub muted: Option<bool>,
    /// Skip startup on eligible offline launches.
    #[arg(long, value_parser = switch, value_name = "on|off")]
    pub quick_launch: Option<bool>,
    /// Download missing covers on the shelf.
    #[arg(long, value_parser = switch, value_name = "on|off")]
    pub auto_fetch_box_art: Option<bool>,
    /// HTTPS address of the cover index.
    #[arg(long, value_parser = art_url)]
    pub box_art_index_url: Option<String>,
    /// Directory containing texture replacements for this game.
    #[arg(long, value_name = "PATH")]
    pub hd_texture_pack: Option<PathBuf>,

    #[arg(long, hide = true)]
    pub expected_rom_sha256: Option<String>,
    /// ROM image or single-game ZIP to boot. Overrides the `ROM` environment variable.
    #[arg(long, value_name = "PATH")]
    pub rom: Option<PathBuf>,

    /// Optional BPS or IPS soft-patch applied in memory to the normalized ROM
    /// before boot without modifying the original ROM file on disk. Forces an
    /// isolated offline dynamic runtime launch with separate derived-image saves.
    #[arg(long, value_name = "PATH")]
    pub patch: Option<PathBuf>,

    /// Suppress any `patch` configured in `fn64.toml` for this launch.
    #[arg(long, conflicts_with = "patch")]
    pub no_patch: bool,

    /// Extracted game-package shard root. Also where `fn64.toml` is looked for
    /// first. (`FN64_SHARD_ROOT`)
    #[arg(long, value_name = "PATH")]
    pub shard_root: Option<PathBuf>,

    /// Identity-checked IPL3 boot context for the rs lane. Required by the rs
    /// lane; ignored by the C lane. (`FN64_BOOT_CONTEXT`)
    #[arg(long, value_name = "PATH")]
    pub boot_context: Option<PathBuf>,

    /// Local user-supplied memory rules file (`.toml` IR or GameShark / Action
    /// Replay code text). Offline-only and unlinked runtime-ROM builds only;
    /// bypasses cached AOT native builds and is refused during netplay.
    #[arg(long, value_name = "PATH")]
    pub memory_rules: Option<PathBuf>,

    /// Ignore any `memory-rules` configured in `fn64.toml` for this launch.
    #[arg(long, conflicts_with = "memory_rules")]
    pub no_memory_rules: bool,

    /// Closed UTF-8 TOML mod profile (`fn64.mod-profile.v1`) pinning ordered
    /// patches, title settings, memory rules, and an optional F1 texture pack.
    /// Offline-only and unlinked runtime-ROM builds only.
    #[arg(long, value_name = "PATH")]
    pub mod_profile: Option<PathBuf>,

    /// Ignore any `mod-profile` configured in `fn64.toml` for this launch.
    #[arg(long, conflicts_with = "mod_profile")]
    pub no_mod_profile: bool,

    /// Internal receipt pin passed by the home window after local approval.
    /// Compared against the recomputed receipt and verified against the local
    /// owner-only approval store; never authority by itself.
    #[arg(long, hide = true, value_name = "SHA256")]
    pub approved_mod_receipt: Option<String>,

    /// Recompiler lane this binary was BUILT with -- `rs` (fn64-cpu-runtime)
    /// or `c` (N64Recomp bodies). Assert-only: the lane is fixed at compile
    /// time by `FN64_RECOMP` in build.rs, so passing a lane this binary was
    /// not built with is a hard error rather than a silent no-op. Use it in a
    /// script to prove you launched the binary you meant to.
    #[arg(long, value_name = "LANE")]
    pub recomp: Option<RecompLane>,

    /// Render backend. `reference` is the software oracle. The default is
    /// `wgpu` when the ROM is supplied at runtime, `reference` for a linked game.
    /// `rt64` needs the `rt64` Cargo feature. (`FN64_RENDER`)
    #[arg(long, value_name = "BACKEND")]
    pub render: Option<RenderBackendKind>,

    /// Accepted for compatibility; selects nothing. A VI edge before a raw-DPC
    /// batch's deterministic retirement deadline always re-presents the
    /// previous field. (`FN64_AUDIO_PRIORITY`)
    #[arg(long, value_name = "BOOL")]
    pub audio_priority: Option<bool>,

    /// Accepted for compatibility; ignored. No host join budget exists.
    /// (`FN64_AUDIO_PRIORITY_JOIN_BUDGET_MS`)
    #[arg(long, value_name = "MS")]
    pub audio_priority_join_budget_ms: Option<u32>,

    /// Disable audio output entirely. (`FN64_NO_AUDIO`)
    #[arg(long)]
    pub no_audio: bool,

    /// Host audio queue & display-latency preset for this session (`safe` = 80 ms
    /// + FIFO baseline, `low` = 40 ms + max-latency-1 preferring `Mailbox`,
    /// else `FifoRelaxed` which may tear on late frames, falling back to `Fifo`).
    #[arg(long, value_enum, value_name = "PRESET")]
    pub latency_preset: Option<LatencyPreset>,

    /// Swapchain present-mode preference for this session (`auto`, `fifo`,
    /// `mailbox`, `fifo-relaxed`, or `immediate`). Honored only if reported as
    /// supported by the active display surface.
    #[arg(long, value_enum, value_name = "MODE")]
    pub present_mode: Option<PresentModePreference>,

    /// Bring the stack/framerate HUD up with the window, without synthesizing
    /// an F3 keypress. (`FN64_HUD`)
    #[arg(long)]
    pub hud: bool,

    /// Buffer up to 15 seconds of host video and audio for clip saving (F9).
    #[arg(long, num_args = 0..=1, default_missing_value = "on", value_parser = switch)]
    pub instant_replay: Option<bool>,

    /// Presentation-only live N64 controller input visualizer overlay for this
    /// session (`true` or `false`).
    #[arg(long, value_name = "BOOL")]
    pub input_overlay: Option<bool>,

    /// Show one split-screen seat (auto, p1-p4, 2p-top/bottom/left/right, off).
    #[arg(long, value_parser = |raw: &str| fn64_ui::settings::SoloScreenCrop::try_from(raw.to_owned()))]
    pub solo_screen_crop: Option<fn64_ui::settings::SoloScreenCrop>,

    /// Trim this many source pixels from each edge of the selected seat.
    #[arg(long)]
    pub crop_inset_px: Option<u32>,

    /// Overscan crop in pixels applied to the presented field. Overrides the
    /// persisted video config for this session only. (`FN64_OVERSCAN`)
    #[arg(long, value_name = "PIXELS")]
    pub overscan: Option<u32>,

    /// Select the original (4:3), widescreen (16:9), or ultrawide (21:9) game camera for this session.
    #[arg(long, value_enum, value_name = "MODE")]
    pub camera: Option<CameraAspect>,

    /// Geometry raster resolution for supported scenes in the linked game.
    #[arg(long, value_enum, value_name = "SCALE")]
    pub render_scale: Option<RenderResolution>,

    /// How the higher-resolution raster is presented for this session:
    /// `crisp-hd` shows it directly, `native-match` keeps each native pixel's
    /// average color (2x and 4x only).
    #[arg(long, value_enum, value_name = "STYLE")]
    pub upscale_style: Option<UpscaleStyle>,

    /// Smoothing of the game's 2D HUD and sprite art at higher resolutions
    /// for this session: `off`, `smooth` (bilinear), `edge-smooth`
    /// (rounds staircase diagonals), or `smart-2d` (2D-only edge-aware
    /// pixel-art upscaling for texture rectangles; leaves 3D geometry untouched).
    #[arg(long, value_enum, value_name = "FILTER")]
    pub sprite_filter: Option<SpriteFilter>,

    /// Anisotropic filtering for host HD presentation: `off`, `4x`, `8x`, or `16x`.
    #[arg(long, value_enum, value_name = "LEVEL")]
    pub anisotropic_filtering: Option<AnisotropicFiltering>,

    /// Texture filter mode for host HD presentation: `authentic`, `nearest`, or `bilinear`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub texture_filter: Option<TextureFilterMode>,

    /// 32-bit color output & sky debanding: `off` (default), `auto` (on at 2x/4x HD), or `on`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub color_32bit: Option<Color32BitMode>,

    /// Host HD HLE geometry precision: `standard` or `high-precision` (float vertex + 32-bit Z).
    #[arg(long, value_enum, value_name = "MODE")]
    pub geometry_precision: Option<GeometryPrecision>,

    /// Hardware MSAA for 2x/4x presentation geometry: `off` or `4x`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub msaa: Option<MsaaMode>,

    /// Screen-space anti-aliasing for this session: `off` or `fxaa`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub anti_aliasing: Option<AntiAliasing>,

    /// Presentation-only VI de-blur toggle for this session (`true` or `false`).
    #[arg(long, value_name = "BOOL")]
    pub vi_deblur: Option<bool>,

    /// Optional CRT post-processing shader for this session: `off`,
    /// `scanlines`, `aperture-grille`, or `studio-monitor`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub crt: Option<CrtMode>,

    /// Integer vertical scaling for this session (`true` or `false`).
    #[arg(long, value_name = "BOOL")]
    pub integer_scale: Option<bool>,

    /// HDR swapchain output policy for this session: `off` or `auto`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub hdr: Option<HdrMode>,

    /// Optional presentation-only remaster lighting (subtle screen-space
    /// contact shadows + soft highlight bloom) for this session: `off` or `subtle`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub remaster_lighting: Option<RemasterLightingMode>,

    /// Presentation-only host display frame-rate target (`native`, `30hz`,
    /// `60hz`, or `120hz`). Decouples host presentation cadence from guest VI
    /// retrace so game logic and audio remain strictly 1.0x; live-switchable
    /// mid-gameplay via the Video settings tab or F6.
    #[arg(long, value_enum, value_name = "TARGET")]
    pub frame_rate: Option<FrameRateTarget>,

    /// Explicit opt-in guarded 3D motion interpolation (`off` or `guarded-3d`).
    /// Defaults to `off` even when `--frame-rate 120hz` is set; adds one game
    /// frame (17–50 ms) of visual delay while keeping audio and input live.
    #[arg(long, value_enum, value_name = "MODE")]
    pub motion_interpolation: Option<MotionInterpolation>,

    /// Presentation-only True Widescreen 3D mode (`classic`, `16:9`, or `21:9`).
    /// Widens HLE perspective 3D scenes using a 2x minimum internal scale while
    /// keeping 2D HUD overlays centered and guest RDRAM / netplay untouched.
    #[arg(long, value_enum, value_name = "MODE")]
    pub widescreen_mode: Option<WidescreenMode>,

    /// Isolate the cost of the pump clocks in a same-build experiment.
    #[arg(long, value_enum, hide = true, conflicts_with = "perf_report")]
    pub perf_probe: Option<PerfProbe>,

    /// Save a local performance report to a new JSON file on game exit.
    #[arg(long, value_name = "FILE")]
    pub perf_report: Option<PathBuf>,

    /// Where F2 screenshots land. (`FN64_SCREENSHOT_DIR`)
    #[arg(long, value_name = "DIR")]
    pub screenshot_dir: Option<PathBuf>,

    /// The game's aligned `__CartRomHandle` BSS address, as hex. Titles the
    /// default probe does not cover need this. (`FN64_CART_HANDLE_VRAM`)
    #[arg(long, value_name = "HEX")]
    pub cart_handle_vram: Option<String>,

    /// How many linked sections stay always-resident. OoT keeps 3; titles
    /// whose section 2 is an overlay bank keep 2. (`FN64_RESIDENT_SECTIONS`)
    #[arg(long, value_name = "COUNT")]
    pub resident_sections: Option<usize>,

    /// For this launch, boot the ROM on the dynamic engine even if a native
    /// build of it is cached.
    #[arg(long)]
    pub no_native: bool,

    /// If the ROM has no native build yet, play it on the dynamic engine at
    /// once and build beside it, instead of building first. Overrides
    /// `[native] play-while-building = false`.
    #[arg(long, visible_alias = "no-launcher", conflicts_with = "build_first")]
    pub no_build_first: bool,

    /// Wait for a cold native build before starting this launch, overriding
    /// `[native] play-while-building = true` in `fn64.toml`.
    #[arg(long, conflicts_with = "no_build_first")]
    pub build_first: bool,

    /// How fn64 starts itself after a game: build `--rom` natively, without a
    /// window, and end.
    #[arg(long, hide = true)]
    pub finish_native_build: bool,

    /// How fn64 tries a game it just built: play the first fields of `--rom`
    /// without a window and say how far it got. Never with the player's files.
    #[arg(long, hide = true, requires_all = ["rom", "profile_dir"])]
    pub trial_start: bool,

    /// The app adds this when the player picks a game on the shelf or drops
    /// one on a window. Offline, such a game starts with the accessory its
    /// cartridge uses.
    #[arg(long, hide = true)]
    pub players_game: bool,

    /// Internal flag paired with `--players-game` by `fn64 play <ROM>` so a
    /// direct CLI launch on a fresh profile creates `saves/` and `states/`
    /// automatically, unlike a relaunch from an already-opened Home window.
    #[arg(long, hide = true)]
    pub direct_play: bool,

    /// Open Video settings before gameplay. A content-free build opens the settings editor.
    #[arg(long, conflicts_with = "demo")]
    pub settings: bool,

    /// Content-free UI demo: the real presentation path driven by a synthetic
    /// RDRAM field. No ROM, no recompilation.
    #[arg(long)]
    pub demo: bool,

    /// Exit the demo after this many frames. (`FN64_DEMO_FRAMES`)
    #[arg(long, value_name = "N")]
    pub demo_frames: Option<u64>,

    /// Start the demo on the custom fullscreen presenter, so shader creation
    /// is exercised without UI automation. (`FN64_DEMO_ZOOM_FILL`)
    #[arg(long)]
    pub demo_zoom_fill: bool,

    /// Presented-frame cache mode. (`FN64_PRESENT_CACHE`)
    #[arg(long, value_name = "MODE")]
    pub present_cache: Option<String>,

    /// Write every presented field to this directory as a PNG.
    /// (`FN64_FRAME_DUMP`)
    #[arg(long, value_name = "DIR")]
    pub frame_dump: Option<PathBuf>,

    /// Drive game input from a controller schedule indexed by successful reads on each port.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["demo", "input_probe", "print_config", "export_app_identity"])]
    pub controller_replay: Option<PathBuf>,

    /// Headless port-one inputs indexed by VI field, one [buttons,x,y] per field.
    #[arg(long, requires = "field_record", conflicts_with_all = ["print_config", "export_app_identity"])]
    pub field_replay: Option<PathBuf>,

    /// New JSON file for field delivery hashes and emulation-thread CPU nanoseconds.
    #[arg(long, requires = "field_replay")]
    pub field_record: Option<PathBuf>,

    /// Replay a field-indexed JSON play script through the real desktop app
    /// (bare `[[buttons, x, y], ...]` array, stamped `{"timing_stamp", "pads"}`
    /// object, or compact `{"fields", "holds"}` object).
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = [
            "controller_replay",
            "field_replay",
            "demo",
            "input_probe",
            "print_config",
            "print_build_info",
            "export_app_identity",
            "room_invite",
            "settings",
        ]
    )]
    pub play_script: Option<PathBuf>,

    /// Write the structured real-play JSON scorecard (`fn64.app-play-report.v1`)
    /// to PATH on clean completion or exit.
    #[arg(long, value_name = "PATH", requires = "play_script")]
    pub play_report: Option<PathBuf>,

    /// Stop `--play-script` replay after N VI fields (must be within the
    /// script's field count; defaults to the full script length).
    #[arg(long, value_name = "N", requires = "play_script")]
    pub fields: Option<u64>,

    /// 1-based VI field where the measured play window begins for
    /// `play_native_share` (defaults to the first pin field, or 1 if none).
    #[arg(long, value_name = "N", requires = "play_script")]
    pub play_window_start: Option<u64>,

    /// Comma-separated 1-based VI field numbers at which to compute
    /// deterministic picture hashes for `--play-report` (e.g. `60,180,300`).
    #[arg(
        long,
        value_name = "FIELDS",
        requires = "play_script",
        value_parser = crate::play_script::parse_pin_field_list
    )]
    pub play_pin_fields: Option<crate::play_script::PinFieldList>,

    #[command(flatten)]
    pub netplay: NetplayCliRaw,

    /// Headless input-seam self-test: drive ONE press of this key through the
    /// real PadState path, assert the game-facing state is non-neutral, and
    /// exit. Proves keyboard -> controller wiring without a keyboard.
    /// (`FN64_INPUT_PROBE`)
    #[arg(long, value_name = "KEY")]
    pub input_probe: Option<String>,

    #[cfg(any(fn64_game_linked, test))]
    /// Capture the linked ROM's scripted match fields offscreen into this
    /// directory with in-memory saves, then exit (no window).
    /// (`FN64_FRAME_CAPTURE_DIR`)
    #[arg(long, value_name = "DIR", conflicts_with_all = ["demo", "input_probe"])]
    pub frame_capture_dir: Option<PathBuf>,

    /// Read settings from this `fn64.toml` instead of searching the shard root
    /// and the platform config directory.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Isolate all per-user config, save files, and cached ROMs under this
    /// directory instead of the platform config/data directories.
    #[arg(long, global = true, value_name = "DIR")]
    pub profile_dir: Option<PathBuf>,
    #[arg(long, hide = true)]
    pub player_id: Option<String>,
    #[arg(long, hide = true, requires = "rom")]
    pub home_action: Option<HomeAction>,
    #[arg(long, hide = true)]
    pub home_notice: Option<String>,
    #[arg(long, hide = true, value_name = "PATH")]
    pub home_exe: Option<PathBuf>,
    #[arg(long, hide = true)]
    pub return_to_home: bool,

    /// Print the fully resolved configuration as TOML and exit. Save the
    /// output as `fn64.toml` to make this run's settings the default.
    #[arg(long)]
    pub print_config: bool,

    /// Print build metadata (version, engine revision, linked title, features)
    /// as JSON and exit.
    #[arg(long, conflicts_with_all = ["demo", "settings", "print_config", "export_app_identity"])]
    pub print_build_info: bool,

    /// Export the cartridge's application metadata and 1024px icon, then exit.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["demo", "settings", "print_config"])]
    pub export_app_identity: Option<PathBuf>,

    /// Opt-in: enable the Debug & Flight Recorder tab in the Settings overlay.
    #[arg(long)]
    pub debug_ui: bool,

    /// Attach the offline ISViewer debug port and print guest lines to stdout.
    #[arg(long)]
    pub isviewer: bool,

    /// Dump original tiles. Supply DIR for RT64 v5 PNGs and associations,
    /// or omit it for native keys in the profile's dumps folder.
    #[arg(long, num_args = 0..=1, value_name = "DIR")]
    pub dump_textures: Option<Option<PathBuf>>,

    /// Reload validated changes to the local HD texture folder during play.
    #[arg(long)]
    pub watch_textures: bool,

    /// Presentation-only HD texture overrides from `<data_dir>/fn64/textures/<rom_sha>/`.
    /// Defaults to `true` when override files are present; pass `--hd-textures false`
    /// to disable replacement textures for this launch.
    #[arg(long, value_name = "BOOL")]
    pub hd_textures: Option<bool>,

    #[cfg_attr(feature = "play-recording", doc = "Record Stage D play to a new file with --rom and a fresh --profile-dir.")]
    #[cfg_attr(not(feature = "play-recording"), doc = "Reserved: record an `fn64.flight-recorder.v1` bundle to PATH (live shell capture wiring is pending; exits loudly on launch).")]
    #[arg(long, value_name = "PATH", conflicts_with = "replay_flight")]
    pub record_flight: Option<PathBuf>,
    /// Use a fresh Controller Pak (true) or a Rumble Pak (false) instead of auto.
    #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
    #[arg(long, requires = "record_flight")]
    pub record_controller_pak: Option<bool>,

    /// Replay an `fn64.flight-recorder.v1` bundle from PATH. Combined with
    /// `--export-video <OUT.{mp4,webm}>`, runs offline frame-perfect video export;
    /// interactive live-shell replay remains pending and exits loudly on launch.
    #[arg(long, value_name = "PATH", conflicts_with = "record_flight")]
    pub replay_flight: Option<PathBuf>,

    /// Render a frame-perfect offline MP4 or WebM video directly from the
    /// `--replay-flight` bundle (container inferred strictly from `.mp4`/`.webm`).
    #[arg(long, value_name = "PATH", conflicts_with = "record_flight")]
    pub export_video: Option<PathBuf>,

    /// Optional cap on total committed VI fields exported by `--export-video`.
    #[arg(long, value_name = "N", requires = "export_video")]
    pub export_video_max_fields: Option<u64>,

    /// Path to the `ffmpeg` executable used by `--export-video` (default: `ffmpeg`).
    #[arg(long, value_name = "PATH", requires = "export_video")]
    pub ffmpeg_bin: Option<PathBuf>,

    /// WebSocket relay URL for lockstep netplay rooms (e.g. `wss://relay.fn64.app`
    /// or `ws://127.0.0.1:8787`). Overrides `[netplay] relay-url` in `fn64.toml`.
    #[arg(long, value_name = "URL")]
    pub relay_url: Option<String>,

    /// Open the Home window directly to Multiplayer Invite Preflight for an
    /// invite URL or room code. Bare invite URLs also open preflight without joining.
    #[arg(
        long,
        value_name = "INVITE",
        conflicts_with_all = ["rom", "demo", "settings", "print_config", "export_app_identity"]
    )]
    pub room_invite: Option<String>,

    /// Loopback address of the app that supervises this netplay runner. The
    /// app passes it when it starts a room's match.
    #[arg(long, value_name = "SOCKET_ADDR", requires = "session")]
    pub room_link: Option<SocketAddr>,

    /// Feature-gated Slice 1F automated motion qualification mode
    /// (`synthetic`, `isolation`, or `metal`). Never accepts external ROM paths.
    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    #[arg(long, hide = true, value_name = "MODE")]
    pub qualify_motion: Option<String>,

    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    #[arg(long, hide = true, value_name = "DIR")]
    pub qualify_motion_out: Option<PathBuf>,

    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    #[arg(long, hide = true, value_name = "RATES")]
    pub qualify_motion_rates: Option<String>,

    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    #[arg(long, hide = true, value_name = "FIELDS")]
    pub qualify_motion_fields: Option<u64>,

    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    #[arg(long, hide = true, value_name = "SLICE")]
    pub qualify_motion_slice: Option<u32>,

    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    #[arg(long, hide = true, value_name = "SCALE")]
    pub qualify_motion_scale: Option<u32>,

    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    #[arg(long, hide = true, value_name = "SAMPLES")]
    pub qualify_motion_samples: Option<u32>,

    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    #[arg(long, hide = true, value_name = "HZ")]
    pub qualify_motion_hz: Option<u32>,

    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    #[arg(long, hide = true, value_name = "RUNS")]
    pub qualify_motion_runs: Option<u32>,
}

/// The on-disk `fn64.toml`. Every field is optional: an absent field falls
/// through to the env-compat layer and then to the struct default, so a
/// two-line config file is a legal config file.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileConfig {
    pub preset: Option<Preset>,
    pub fullscreen: Option<bool>,
    pub quick_launch: Option<bool>,
    pub auto_fetch_box_art: Option<bool>,
    pub box_art_index_url: Option<String>,
    pub hd_texture_pack: Option<PathBuf>,
    #[serde(default)]
    pub rom: Option<PathBuf>,
    #[serde(default)]
    pub patch: Option<PathBuf>,
    #[serde(default)]
    pub shard_root: Option<PathBuf>,
    #[serde(default)]
    pub boot_context: Option<PathBuf>,
    #[serde(default)]
    pub memory_rules: Option<PathBuf>,
    #[serde(default)]
    pub mod_profile: Option<PathBuf>,
    #[serde(default)]
    pub recomp: Option<RecompLane>,
    #[serde(default)]
    pub render: Option<RenderBackendKind>,
    #[serde(default)]
    pub audio: FileAudio,
    #[serde(default)]
    pub video: FileVideo,
    #[serde(default)]
    pub boot: FileBoot,
    #[serde(default)]
    pub diagnostics: FileDiagnostics,
    #[serde(default)]
    pub debug: FileDebug,
    #[serde(default)]
    pub netplay: Option<FileNetplay>,
    #[serde(default)]
    pub native: FileNative,
    #[serde(default)]
    pub wgpu: FileWgpu,
    /// Optional legacy-imported input configuration (`[input]`).
    #[serde(default)]
    pub input: Option<toml::Table>,
    /// Global modern controls preferences & user custom presets (`[controls]`).
    #[serde(default)]
    pub controls: FileControlsConfig,
    /// Per-ROM overrides keyed by lowercase 64-hex normalized ROM SHA-256
    /// (`[game.<sha256>]`).
    #[serde(default)]
    pub game: BTreeMap<String, FileGameConfig>,
}

/// Global modern controls configuration persisted cleanly under `[controls]` in `fn64.toml`.
#[derive(Debug, Default, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct FileControlsConfig {
    /// Active default built-in or custom preset id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_preset: Option<String>,
    /// Optional per-port active preset ids (`p1`..`p4`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_presets: BTreeMap<crate::input_map::PlayerPort, String>,
    /// Optional manual controller profile override for P1 (`None` = Auto).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_override: Option<fn64_ui::ControllerProfile>,
    /// Optional per-port manual controller profile overrides (`p1`..`p4`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_profile_overrides:
        BTreeMap<crate::input_map::PlayerPort, fn64_ui::ControllerProfile>,
    /// User-saved custom control presets (`[[controls.custom-presets]]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_presets: Vec<crate::input_map::CustomControlPreset>,
}

impl FileControlsConfig {
    pub fn is_empty(&self) -> bool {
        self.default_preset.is_none()
            && self.port_presets.is_empty()
            && self.profile_override.is_none()
            && self.port_profile_overrides.is_empty()
            && self.custom_presets.is_empty()
    }
}

/// Per-game controls assignment & binding overrides persisted under `[game.<sha256>.controls]`
/// in `fn64.toml`.
#[derive(Debug, Default, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct FileGameControlsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_presets: BTreeMap<crate::input_map::PlayerPort, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_override: Option<crate::input_map::ProfileOverride>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_profile_overrides:
        BTreeMap<crate::input_map::PlayerPort, crate::input_map::ProfileOverride>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadzone: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub octagonal_gate: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rumble_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_stick: Option<crate::input_map::RightStickConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gamepad: BTreeMap<crate::input_map::N64Button, gilrs::Button>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub gamepad_unbound: std::collections::BTreeSet<crate::input_map::N64Button>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_gamepads: BTreeMap<
        crate::input_map::PlayerPort,
        BTreeMap<crate::input_map::N64Button, gilrs::Button>,
    >,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keyboard: BTreeMap<crate::input_map::N64Button, winit::keyboard::KeyCode>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub keyboard_unbound: std::collections::BTreeSet<crate::input_map::N64Button>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keyboard_stick: BTreeMap<crate::input_map::StickDir, winit::keyboard::KeyCode>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub keyboard_stick_unbound: std::collections::BTreeSet<crate::input_map::StickDir>,
}

impl FileGameControlsConfig {
    pub fn from_game_input_profile(p: &crate::input_map::GameInputProfile) -> Self {
        Self {
            preset: p.active_preset_id.clone(),
            port_presets: p.port_preset_ids.clone(),
            profile_override: p.profile_override,
            port_profile_overrides: p.port_profile_overrides.clone(),
            deadzone: p.deadzone,
            octagonal_gate: p.octagonal_gate,
            rumble_enabled: p.rumble_enabled,
            right_stick: p.right_stick,
            gamepad: p.gamepad.clone(),
            gamepad_unbound: p.gamepad_unbound.clone(),
            port_gamepads: p.port_gamepads.clone(),
            keyboard: p.keyboard.clone(),
            keyboard_unbound: p.keyboard_unbound.clone(),
            keyboard_stick: p.keyboard_stick.clone(),
            keyboard_stick_unbound: p.keyboard_stick_unbound.clone(),
        }
    }

    pub fn to_game_input_profile(&self) -> crate::input_map::GameInputProfile {
        let controller_preset = self
            .preset
            .as_deref()
            .and_then(fn64_ui::BuiltInPreset::from_id)
            .map(|b| crate::input_map::StoredControllerPreset::from(b.to_legacy_preset()));
        crate::input_map::GameInputProfile {
            keyboard: self.keyboard.clone(),
            keyboard_unbound: self.keyboard_unbound.clone(),
            keyboard_stick: self.keyboard_stick.clone(),
            keyboard_stick_unbound: self.keyboard_stick_unbound.clone(),
            gamepad: self.gamepad.clone(),
            gamepad_unbound: self.gamepad_unbound.clone(),
            port_gamepads: self.port_gamepads.clone(),
            controller_preset,
            active_preset_id: self.preset.clone(),
            port_preset_ids: self.port_presets.clone(),
            profile_override: self.profile_override,
            port_profile_overrides: self.port_profile_overrides.clone(),
            deadzone: self.deadzone,
            stick_sensitivity: None,
            octagonal_gate: self.octagonal_gate,
            right_stick: self.right_stick,
            mouse_routing: None,
            rumble_enabled: self.rumble_enabled,
            rumble_intensity: None,
        }
        .sanitized()
    }

    pub fn is_empty(&self) -> bool {
        self.preset.is_none()
            && self.port_presets.is_empty()
            && self.profile_override.is_none()
            && self.port_profile_overrides.is_empty()
            && self.deadzone.is_none()
            && self.octagonal_gate.is_none()
            && self.rumble_enabled.is_none()
            && self.right_stick.is_none()
            && self.gamepad.is_empty()
            && self.gamepad_unbound.is_empty()
            && self.port_gamepads.is_empty()
            && self.keyboard.is_empty()
            && self.keyboard_unbound.is_empty()
            && self.keyboard_stick.is_empty()
            && self.keyboard_stick_unbound.is_empty()
    }
}

/// Atomically persist `[controls]` (custom presets & global defaults) into
/// `fn64.toml` without disturbing any unrelated sections or keys.
pub fn save_controls_to_fn64_toml(
    file: &Path,
    controls: &FileControlsConfig,
) -> std::io::Result<()> {
    let mut root = read_fn64_toml_for_edit(file)?;
    if controls.is_empty() {
        root.remove("controls");
    } else {
        let value = toml::Value::try_from(controls).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("cannot serialize [controls]: {err}"),
            )
        })?;
        root.insert("controls".into(), value);
    }
    let text = toml::to_string_pretty(&root).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("cannot serialize fn64.toml: {err}"),
        )
    })?;
    crate::video_config::write_atomic(file, &text)
}

/// Atomically persist (`Some`) or clear (`None`) `[game.<sha256>.controls]` in
/// `fn64.toml` without disturbing any other game or video/audio settings.
///
/// Any pre-existing case-variant `[game.<UPPER_SHA>]` table is merged into the
/// canonical lowercase `[game.<sha256>]` table so unrelated video/title keys
/// are preserved and never shadowed by a duplicate table.
pub fn save_game_controls_to_fn64_toml(
    file: &Path,
    rom_sha256: &str,
    controls: Option<&FileGameControlsConfig>,
) -> std::io::Result<()> {
    let lower = rom_sha256.to_ascii_lowercase();
    if !fn64_boot_harness::is_valid_sha256_hex(&lower) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid rom_sha256 for [game.<sha256>.controls]",
        ));
    }
    let mut root = read_fn64_toml_for_edit(file)?;
    let should_remove = controls.is_none_or(FileGameControlsConfig::is_empty);
    if should_remove {
        if let Some(games) = root.get_mut("game").and_then(toml::Value::as_table_mut) {
            let matching_keys: Vec<String> = games
                .keys()
                .filter(|k| k.eq_ignore_ascii_case(&lower))
                .cloned()
                .collect();
            for key in matching_keys {
                if let Some(entry) = games.get_mut(&key).and_then(toml::Value::as_table_mut) {
                    entry.remove("controls");
                    if entry.is_empty() {
                        games.remove(&key);
                    }
                }
            }
            if games.is_empty() {
                root.remove("game");
            }
        }
    } else if let Some(cfg) = controls {
        let value = toml::Value::try_from(cfg).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("cannot serialize [game.{lower}.controls]: {err}"),
            )
        })?;
        let games = root
            .entry("game")
            .or_insert_with(|| toml::Table::new().into())
            .as_table_mut()
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "`game` is not a table")
            })?;
        // Merge any pre-existing case-variant `[game.<UPPER_SHA>]` keys into
        // the canonical lowercase entry so existing video/title settings are
        // never shadowed or duplicated.
        let variant_keys: Vec<String> = games
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(&lower) && *k != &lower)
            .cloned()
            .collect();
        let mut merged_from_variants = toml::Table::new();
        for variant in variant_keys {
            if let Some(toml::Value::Table(tbl)) = games.remove(&variant) {
                for (k, v) in tbl {
                    merged_from_variants.entry(k).or_insert(v);
                }
            }
        }
        let entry = games
            .entry(lower)
            .or_insert_with(|| toml::Table::new().into())
            .as_table_mut()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "`game.<sha256>` is not a table",
                )
            })?;
        for (k, v) in merged_from_variants {
            entry.entry(k).or_insert(v);
        }
        entry.insert("controls".into(), value);
    }
    let text = toml::to_string_pretty(&root).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("cannot serialize fn64.toml: {err}"),
        )
    })?;
    crate::video_config::write_atomic(file, &text)
}

/// Merge `[controls]` custom presets and `[game.<sha256>.controls]` overrides
/// from `fn64.toml` into `config` (100% backwards-compatible: missing or older
/// `fn64.toml` files without `[controls]` are a clean no-op).
pub fn load_controls_from_fn64_toml(file: &Path, config: &mut crate::input_map::InputConfig) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let Ok(parsed) = config_parse::parse_file_config(&text) else {
        return;
    };
    let file_cfg = parsed.config;
    if let Some(default_preset) = file_cfg.controls.default_preset {
        if config.active_preset_id.is_none() {
            config.active_preset_id = Some(default_preset);
        }
    }
    for (port, preset_id) in file_cfg.controls.port_presets {
        config.port_preset_ids.entry(port).or_insert(preset_id);
    }
    if let Some(prof) = file_cfg.controls.profile_override {
        config
            .profile_overrides
            .entry(crate::input_map::PlayerPort::P1)
            .or_insert(prof);
    }
    for (port, prof) in file_cfg.controls.port_profile_overrides {
        config.profile_overrides.entry(port).or_insert(prof);
    }
    for preset in file_cfg.controls.custom_presets {
        let clean = preset.sanitized();
        if !config.custom_presets.iter().any(|p| p.id == clean.id) {
            config.custom_presets.push(clean);
        }
    }
    let games = FileConfig::normalized_games(file_cfg.game, false);
    for (sha, game) in games {
        if let Some(game_ctrl) = game.controls {
            if !game_ctrl.is_empty() {
                config
                    .game_profiles
                    .entry(sha)
                    .or_insert_with(|| game_ctrl.to_game_input_profile());
            }
        }
    }
}

impl FileConfig {
    /// Normalize valid 64-hex `[game.<sha256>]` keys to lowercase (exact
    /// lowercase wins deterministically on case collision) and skip invalid
    /// keys (such as `[game.defaults]`) instead of panicking at startup.
    pub(crate) fn normalized_games(
        raw_games: BTreeMap<String, FileGameConfig>,
        warn: bool,
    ) -> BTreeMap<String, FileGameConfig> {
        let mut games = BTreeMap::new();
        let mut non_canonical = Vec::new();
        for (raw_key, entry) in raw_games {
            if fn64_boot_harness::is_valid_sha256_hex(&raw_key) {
                games.insert(raw_key, entry);
            } else {
                let lower = raw_key.to_ascii_lowercase();
                if fn64_boot_harness::is_valid_sha256_hex(&lower) {
                    non_canonical.push((raw_key, lower, entry));
                } else if warn {
                    eprintln!(
                        "[fn64-shell] WARNING: ignoring invalid [game.{raw_key:?}] key in \
                         fn64.toml (expected a 64-character hex SHA-256)"
                    );
                }
            }
        }
        for (raw_key, lower, entry) in non_canonical {
            if games.contains_key(&lower) {
                if warn {
                    eprintln!(
                        "[fn64-shell] WARNING: ignoring duplicate [game.{raw_key:?}] key in \
                         fn64.toml because [game.{lower:?}] is already defined"
                    );
                }
            } else {
                games.insert(lower, entry);
            }
        }
        games
    }
}

/// Where this process finds `fn64.toml`, to read it again after it started.
#[derive(Clone, Debug)]
pub struct ConfigLocation(Vec<PathBuf>);

impl ConfigLocation {
    /// The choice saved under `[game.<sha256>.settings]`, if there is one.
    pub fn saved_game_setting(
        &self,
        rom_sha256: &str,
        key: &str,
    ) -> std::io::Result<Option<toml::Value>> {
        for path in &self.0 {
            let text = match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let config: FileConfig = toml::from_str(&text).map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{} is malformed: {error}", path.display()),
                )
            })?;
            let games = FileConfig::normalized_games(config.game, false);
            return Ok(games
                .get(&rom_sha256.to_ascii_lowercase())
                .and_then(|game| game.settings.get(key))
                .cloned());
        }
        Ok(None)
    }
}

/// Per-title overrides under `[game.<sha256>]` in `fn64.toml`.
#[derive(Debug, Default, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileGameConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<CameraAspect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_scale: Option<RenderResolution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upscale_style: Option<UpscaleStyle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sprite_filter: Option<SpriteFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anisotropic_filtering: Option<AnisotropicFiltering>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture_filter: Option<TextureFilterMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_32bit: Option<Color32BitMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry_precision: Option<GeometryPrecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msaa: Option<MsaaMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anti_aliasing: Option<AntiAliasing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vi_deblur: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crt: Option<CrtMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integer_scale: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdr: Option<HdrMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaster_lighting: Option<RemasterLightingMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<FrameRateTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion_interpolation: Option<MotionInterpolation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub widescreen_mode: Option<WidescreenMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overscan: Option<u32>,
    /// Declarative per-title `SettingDecl` overrides (`key = value`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, toml::Value>,
    /// Per-game controls preset assignment & overrides (`[game.<sha256>.controls]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controls: Option<FileGameControlsConfig>,
}

impl FileGameConfig {
    fn is_empty(&self) -> bool {
        self.camera.is_none()
            && self.render_scale.is_none()
            && self.upscale_style.is_none()
            && self.sprite_filter.is_none()
            && self.anisotropic_filtering.is_none()
            && self.texture_filter.is_none()
            && self.color_32bit.is_none()
            && self.geometry_precision.is_none()
            && self.msaa.is_none()
            && self.anti_aliasing.is_none()
            && self.vi_deblur.is_none()
            && self.crt.is_none()
            && self.integer_scale.is_none()
            && self.hdr.is_none()
            && self.remaster_lighting.is_none()
            && self.frame_rate.is_none()
            && self.motion_interpolation.is_none()
            && self.widescreen_mode.is_none()
            && self.title.is_none()
            && self.genre.is_none()
            && self.overscan.is_none()
            && self.settings.is_empty()
            && self.controls.as_ref().is_none_or(FileGameControlsConfig::is_empty)
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileAudio {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub priority: Option<bool>,
    #[serde(default)]
    pub priority_join_budget_ms: Option<u32>,
    #[serde(default)]
    pub volume: Option<f32>,
    #[serde(default)]
    pub music_volume: Option<f32>,
    #[serde(default)]
    pub sfx_volume: Option<f32>,
    #[serde(default)]
    pub muted: Option<bool>,
    #[serde(default)]
    pub mute_on_unfocus: Option<bool>,
    #[serde(default)]
    pub limiter: Option<bool>,
    #[serde(default)]
    pub audio_pack: Option<bool>,
    #[serde(default)]
    pub latency_preset: Option<LatencyPreset>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileVideo {
    pub solo_screen_crop: Option<fn64_ui::settings::SoloScreenCrop>,
    pub crop_inset_px: Option<u32>,
    pub instant_replay: Option<bool>,
    #[serde(default)]
    pub hud: Option<bool>,
    #[serde(default)]
    pub input_overlay: Option<bool>,
    #[serde(default)]
    pub overscan: Option<u32>,
    #[serde(default)]
    pub zoom_fill: Option<bool>,
    #[serde(default)]
    pub widescreen_mode: Option<crate::video_config::WidescreenMode>,
    #[serde(default)]
    pub display_filter: Option<DisplayFilter>,
    #[serde(default)]
    pub camera: Option<CameraAspect>,
    #[serde(default)]
    pub render_scale: Option<RenderResolution>,
    #[serde(default)]
    pub upscale_style: Option<UpscaleStyle>,
    #[serde(default)]
    pub sprite_filter: Option<SpriteFilter>,
    #[serde(default)]
    pub anisotropic_filtering: Option<AnisotropicFiltering>,
    #[serde(default)]
    pub texture_filter: Option<TextureFilterMode>,
    #[serde(default)]
    pub color_32bit: Option<Color32BitMode>,
    #[serde(default)]
    pub geometry_precision: Option<GeometryPrecision>,
    #[serde(default)]
    pub msaa: Option<MsaaMode>,
    #[serde(default)]
    pub anti_aliasing: Option<AntiAliasing>,
    #[serde(default)]
    pub vi_deblur: Option<bool>,
    #[serde(default)]
    pub crt: Option<CrtMode>,
    #[serde(default)]
    pub integer_scale: Option<bool>,
    #[serde(default)]
    pub hdr: Option<HdrMode>,
    #[serde(default)]
    pub remaster_lighting: Option<RemasterLightingMode>,
    #[serde(default)]
    pub frame_rate: Option<FrameRateTarget>,
    #[serde(default)]
    pub motion_interpolation: Option<MotionInterpolation>,
    #[serde(default)]
    pub present_mode: Option<PresentModePreference>,
    #[serde(default)]
    pub ui_scale: Option<fn64_ui::couch::UiScaleMode>,
    #[serde(default)]
    pub screenshot_dir: Option<PathBuf>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileBoot {
    #[serde(default)]
    pub cart_handle_vram: Option<String>,
    #[serde(default)]
    pub resident_sections: Option<usize>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileDiagnostics {
    #[serde(default)]
    pub present_cache: Option<String>,
    #[serde(default)]
    pub frame_dump: Option<PathBuf>,
    #[serde(default)]
    pub demo_frames: Option<u64>,
    #[serde(default)]
    pub demo_zoom_fill: Option<bool>,
    #[serde(default)]
    pub input_probe: Option<String>,
    #[cfg(any(fn64_game_linked, test))]
    #[serde(default)]
    pub frame_capture_dir: Option<PathBuf>,
}

/// The `[wgpu]` table: `fn64-render-wgpu`'s seven launch-time probe knobs.
///
/// All seven are `diagnostic`-class, so none has a CLI flag. They still get a
/// file key and an environment rung, because before task 2.2b the backend read
/// each of these variables itself at construction, and the plan's precedence
/// keeps `FN64_*` working "for one release for scripts". Resolving them to a
/// hardcoded default here would have made seven documented variables silently
/// do nothing -- a silent fallback, which is the failure mode this whole task
/// exists to remove.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileDpcReadbackMode {
    MaterializeHostDigest,
    DeferredGpuResident,
}

impl From<FileDpcReadbackMode> for fn64_render_wgpu::DpcReadbackMode {
    fn from(mode: FileDpcReadbackMode) -> Self {
        match mode {
            FileDpcReadbackMode::MaterializeHostDigest => Self::MaterializeHostDigest,
            FileDpcReadbackMode::DeferredGpuResident => Self::DeferredGpuResident,
        }
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileWgpu {
    #[serde(default)]
    pub gpu_triangle_draw: Option<bool>,
    #[serde(default)]
    pub diagnostic_tmem_projection: Option<bool>,
    #[serde(default)]
    pub compute_raster_probe: Option<bool>,
    #[serde(default)]
    pub compute_raster_chain_probe: Option<bool>,
    #[serde(default)]
    pub compute_raster_replace: Option<bool>,
    #[serde(default)]
    pub raw_dpc_task_compute: Option<bool>,
    #[serde(default)]
    pub raw_dpc_task_cpu_color_batch: Option<bool>,
    #[serde(default)]
    pub dpc_readback_mode: Option<FileDpcReadbackMode>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileDebug {
    #[serde(default)]
    pub ui: Option<bool>,
    #[serde(default)]
    pub dump_textures: Option<bool>,
    #[serde(default)]
    pub hd_textures: Option<bool>,
    #[serde(default)]
    pub record_flight: Option<PathBuf>,
    #[serde(default)]
    pub replay_flight: Option<PathBuf>,
    #[serde(default)]
    pub export_video: Option<PathBuf>,
    #[serde(default)]
    pub export_video_max_fields: Option<u64>,
    #[serde(default)]
    pub ffmpeg_bin: Option<PathBuf>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileNetplay {
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(flatten)]
    pub session: NetplayCliRaw,
}

/// The `[native]` table: games compiled on this machine.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileNative {
    #[serde(default)]
    pub automatic: Option<bool>,
    #[serde(default)]
    pub beside_game: Option<BesideGame>,
    #[serde(default, alias = "play_while_building")]
    pub play_while_building: Option<bool>,
    #[serde(default)]
    pub concurrency: Option<fn64_ui::couch::BuildConcurrency>,
}

/// When games are compiled to native code. Set in `fn64.toml`; the app exposes
/// switches for `automatic`, `play-while-building`, and `concurrency`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeKnobs {
    /// Compile games the player added or played, without being asked, and a
    /// game they start before it starts.
    pub automatic: bool,
    pub beside_game: BesideGame,
    /// Opt-in play-now preference: on an attended cold launch without a cached
    /// native build, start immediately on the dynamic fallback engine and
    /// compile in the background instead of holding on the build-wait screen.
    /// Defaults to `false` (Build-First Native AOT); pass `--no-build-first`
    /// or set `play-while-building = true` in `fn64.toml` to skip waiting.
    pub play_while_building: bool,
    /// Bounded concurrent build slots (`Auto` = 2 on >=8 cores, 1 on <8 cores;
    /// or explicit `1` / `2`).
    pub concurrency: fn64_ui::couch::BuildConcurrency,
}

impl Default for NativeKnobs {
    fn default() -> Self {
        Self {
            automatic: true,
            beside_game: BesideGame::default(),
            play_while_building: false,
            concurrency: fn64_ui::couch::BuildConcurrency::Auto,
        }
    }
}

/// Read an existing `fn64.toml` into a mutable TOML table before saving UI
/// edits, refusing to overwrite a malformed file (syntax error or invalid
/// value) while allowing forward/backward-compatible unknown keys.
pub(crate) fn read_fn64_toml_for_edit(path: &Path) -> std::io::Result<toml::Table> {
    let malformed = |error: &dyn std::fmt::Display| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("refusing to overwrite malformed {}: {error}", path.display()),
        )
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(toml::Table::new());
        }
        Err(error) => return Err(error),
    };
    let _ = parse_file_config(&text).map_err(|error| malformed(&error))?;
    toml::from_str::<toml::Table>(&text).map_err(|error| malformed(&error))
}

fn save_native_value(
    file: &Path,
    key: &str,
    remove_alias: Option<&str>,
    value: toml::Value,
) -> std::io::Result<()> {
    let malformed = |error: &dyn std::fmt::Display| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("refusing to overwrite malformed {}: {error}", file.display()),
        )
    };
    let mut root = read_fn64_toml_for_edit(file)?;
    let table = root
        .entry("native")
        .or_insert_with(|| toml::Table::new().into())
        .as_table_mut()
        .ok_or_else(|| malformed(&"`native` is not a table"))?;
    if let Some(alias) = remove_alias {
        table.remove(alias);
    }
    table.insert(key.into(), value);
    let text = toml::to_string_pretty(&root).expect("serialize fn64.toml");
    crate::video_config::write_atomic(file, &text)
}

fn save_native_bool(
    file: &Path,
    key: &str,
    remove_alias: Option<&str>,
    on: bool,
) -> std::io::Result<()> {
    save_native_value(file, key, remove_alias, on.into())
}

/// Save `[native] automatic` in the `fn64.toml` at `file`, keeping the rest.
pub fn save_automatic_native(file: &Path, on: bool) -> std::io::Result<()> {
    save_native_bool(file, "automatic", None, on)
}

/// Save `[native] play-while-building` in the `fn64.toml` at `file`, keeping
/// all unrelated settings intact.
pub fn save_play_while_building(file: &Path, on: bool) -> std::io::Result<()> {
    save_native_bool(
        file,
        "play-while-building",
        Some("play_while_building"),
        on,
    )
}

/// Save `[native] concurrency` (`"auto"`, `"1"`, or `"2"`) in the `fn64.toml`
/// at `file`, keeping all unrelated settings intact.
pub fn save_build_concurrency(
    file: &Path,
    concurrency: fn64_ui::couch::BuildConcurrency,
) -> std::io::Result<()> {
    save_native_value(
        file,
        "concurrency",
        None,
        toml::Value::String(concurrency.toml_token().to_owned()),
    )
}

pub(crate) const DEFAULT_RELAY_URL: &str = "wss://relay.fn64.app";

/// Match only the supported invite origins. Leave validation and confirmation to preflight.
pub(crate) fn room_link_prefix(text: &str) -> Option<&'static str> {
    ["fn64://join/", "fn64://room/", "https://fn64.app/join/"]
        .into_iter()
        .find(|prefix| {
            text.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
}

pub(crate) fn is_room_deep_link_arg(arg: &std::ffi::OsStr) -> bool {
    arg.to_str()
        .is_some_and(|text| room_link_prefix(text.trim()).is_some())
}

/// Normalize the first file argument before parsing and before replacing it on relaunch.
pub(crate) fn normalize_rom_argv(mut args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    if args.get(1).is_some_and(|arg| {
        !arg.as_encoded_bytes().starts_with(b"-")
            && !is_room_deep_link_arg(arg)
            && std::path::Path::new(arg).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("7z")
                    || fn64_ui::couch::ROM_EXTENSIONS
                        .iter()
                        .any(|suffix| ext.eq_ignore_ascii_case(suffix))
            })
    }) {
        args.insert(1, "--rom".into());
    }
    args
}

/// Route a bare URL from an OS handler through the existing invite flag.
pub(crate) fn normalize_deep_link_argv(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<_> = args.into_iter().collect();
    for index in 1..args.len() {
        let arg = &args[index];
        if arg == "--" || arg == "--room-invite" {
            break;
        }
        if is_room_deep_link_arg(arg) {
            args.insert(index, "--room-invite".into());
            break;
        }
    }
    args
}

/// Opt-in Debug tab and Input Flight Recorder configuration (resolved strictly
/// from CLI > `fn64.toml` > default; zero `FN64_*` environment variables).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugKnobs {
    pub isviewer: bool,
    pub ui: bool,
    pub dump_textures: bool,
    pub rt64_dump_dir: Option<PathBuf>,
    pub watch_textures: bool,
    pub hd_textures: bool,
    #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
    pub record_controller_pak: Option<bool>,
    pub record_flight: Option<PathBuf>,
    pub replay_flight: Option<PathBuf>,
    pub export_video: Option<PathBuf>,
    pub export_video_max_fields: Option<u64>,
    pub ffmpeg_bin: Option<PathBuf>,
}

impl Default for DebugKnobs {
    fn default() -> Self {
        Self {
            isviewer: false,
            ui: false,
            dump_textures: false,
            rt64_dump_dir: None,
            watch_textures: false,
            hd_textures: true,
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            record_controller_pak: None,
            record_flight: None,
            replay_flight: None,
            export_video: None,
            export_video_max_fields: None,
            ffmpeg_bin: None,
        }
    }
}

/// Everything the shell's boot path used to read out of the environment,
/// resolved exactly once.
///
/// Sub-structs group by the subsystem that consumes them, so a call site takes
/// `&knobs.video` rather than the whole struct and the compiler says which
/// settings a function actually depends on.
#[derive(Debug, Clone)]
pub struct Knobs {
    pub standalone: bool,
    pub fullscreen: bool,
    pub quick_launch: Option<bool>,
    pub auto_fetch_box_art: Option<bool>,
    pub box_art_index_url: Option<String>,
    pub hd_texture_pack: Option<PathBuf>,
    pub audio_cli_volume: Option<u8>,
    pub audio_cli_muted: Option<bool>,
    pub player_paths: Option<crate::profile_paths::ProfilePaths>,
    /// Explicit household player id pinned on the command line (preserved across
    /// Return to Library so Home reopens on the game's player).
    pub player_id: Option<String>,
    /// ROM image to boot. `None` means "the `ROM` environment variable", which
    /// is what the build-time intake contract has always used.
    pub rom: Option<PathBuf>,
    /// Optional BPS or IPS soft-patch applied in memory to the normalized ROM.
    pub patch: Option<PathBuf>,
    /// Extracted game-package shard root.
    pub shard_root: Option<PathBuf>,
    /// Identity-checked IPL3 boot context. Required by the rs lane.
    pub boot_context: Option<PathBuf>,
    /// Local user-supplied memory rules file (`--memory-rules` / `fn64.toml`).
    pub memory_rules: Option<PathBuf>,
    /// True when `--no-memory-rules` was explicitly passed on the CLI.
    pub no_memory_rules: bool,
    /// Closed mod profile manifest (`--mod-profile` / `fn64.toml`).
    pub mod_profile: Option<PathBuf>,
    /// Internal comparison pin for an approved mod profile receipt (`R`).
    pub approved_mod_receipt: Option<String>,
    pub expected_rom_sha256: Option<String>,
    pub recomp: RecompLane,
    pub render: RenderKnobs,
    pub audio: AudioKnobs,
    pub video: VideoKnobs,
    pub boot: BootKnobs,
    pub diagnostics: DiagnosticKnobs,
    pub debug: DebugKnobs,
    pub netplay_relay_url: String,
    /// Optional invite URL or room code supplied at startup (`--room-invite`
    /// or OS URL deep-link argument) to open directly in Invite Preflight.
    pub room_invite: Option<String>,
    pub native: NativeKnobs,
    /// Ignore a cached native build of `rom`. May also be set at runtime when a
    /// cold launch falls back to Dynamic (`main.rs::enter_native_build`).
    pub no_native: bool,
    /// True only when the user explicitly passed `--no-native` on the CLI
    /// (distinct from dynamic fallback for a cold launch with no cached build).
    pub explicit_no_native: bool,
    /// Do not hold `rom` back until its native build is there.
    pub no_build_first: bool,
    /// Wait for a cold native build, overriding `[native] play-while-building`.
    pub force_build_first: bool,
    /// Why `rom` plays on the dynamic engine, if the player should be told.
    pub dynamic_note: Option<String>,
    pub finish_native_build: bool,
    pub trial_start: bool,
    /// The player picked `rom` in the app; see [`Self::is_players_own_game`].
    pub players_game: bool,
    /// True when a direct player launch (`fn64 play`, `--standalone`, or
    /// `--quick-launch=on` without an open Home window) may create missing
    /// `saves/` and `states/` folders in a fresh profile.
    pub may_create_saves_dir: bool,
    pub home_action: HomeAction,
    /// Calm notice displayed in Home after returning cleanly from a stopped game.
    pub home_notice: Option<String>,
    /// Explicit return-to-Home relaunch (suppresses configured/env ROM boot).
    pub return_to_home: bool,
    pub settings: bool,
    /// Content-free UI demo instead of a game boot.
    pub demo: bool,
    /// Print the resolved configuration as TOML and exit.
    pub print_config: bool,
    /// Print build metadata as JSON and exit.
    pub print_build_info: bool,
    pub controller_replay: Option<PathBuf>,
    pub field_replay: Option<FieldReplayPaths>,
    pub play_script: Option<crate::play_script::PlayScriptKnobs>,
    pub netplay: Option<NetplayConfig>,
    /// The app whose room this runner plays in.
    pub room_link: Option<SocketAddr>,
    pub export_app_identity: Option<PathBuf>,
    /// Isolated profile root (`--profile-dir <DIR>`).
    pub profile_dir: Option<PathBuf>,
    /// Per-ROM `[game.<sha256>]` overrides from `fn64.toml` (with any active
    /// CLI video overrides cleared so CLI > `[game.<sha256>]` > `[video]`).
    pub games: BTreeMap<String, FileGameConfig>,
    /// Video overrides originating strictly from CLI flags or `FN64_*` env vars
    /// (never from `fn64.toml`), so settings persisted in the user's profile
    /// `fn64.toml` stay editable in the UI rather than acting as immutable
    /// session overrides.
    pub video_cli_overrides: VideoKnobs,
    /// Audio latency preset override originating strictly from `--latency-preset`.
    pub audio_cli_latency_preset: Option<LatencyPreset>,
    /// Path of the `fn64.toml` file loaded during process startup, if any.
    pub config_source_path: Option<PathBuf>,
    /// Feature-gated Slice 1F synthetic motion qualification request.
    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    pub qualify_motion: Option<QualifyMotionCli>,
}

#[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
fn is_local_connection_marker(value: &std::ffi::OsStr) -> bool {
    let Some(value) = value.to_str() else {
        return false;
    };
    let mut fields = value.split_ascii_whitespace();
    let loopback = |ip: &str| {
        ip.parse::<std::net::IpAddr>()
            .is_ok_and(|addr| addr.is_loopback())
    };
    // Both ports must be zero. A real SSH login can also use loopback.
    matches!(
        (fields.next(), fields.next(), fields.next(), fields.next(), fields.next()),
        (Some(client), Some("0"), Some(server), Some("0"), None)
            if loopback(client) && loopback(server)
    )
}

#[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualifyMotionCli {
    pub mode: String,
    pub out_dir: PathBuf,
    pub rates: Vec<u32>,
    pub fields: u64,
    pub slice: u32,
    pub scale: u32,
    pub samples: u32,
    pub hz: u32,
    pub runs: u32,
    pub ssh_session: bool,
}

impl PartialEq for Knobs {
    fn eq(&self, other: &Self) -> bool {
        // Compare all resolved knob values; provenance metadata
        // (`video_cli_overrides`, `config_source_path`) records *where* a
        // value came from rather than *what* the run resolved to.
        self.standalone == other.standalone
            && self.fullscreen == other.fullscreen
            && self.quick_launch == other.quick_launch
            && self.auto_fetch_box_art == other.auto_fetch_box_art
            && self.box_art_index_url == other.box_art_index_url
            && self.hd_texture_pack == other.hd_texture_pack
            && self.rom == other.rom
            && self.expected_rom_sha256 == other.expected_rom_sha256
            && self.patch == other.patch
            && self.shard_root == other.shard_root
            && self.boot_context == other.boot_context
            && self.memory_rules == other.memory_rules
            && self.mod_profile == other.mod_profile
            && self.approved_mod_receipt == other.approved_mod_receipt
            && self.recomp == other.recomp
            && self.render == other.render
            && self.audio == other.audio
            && self.video == other.video
            && self.boot == other.boot
            && self.diagnostics == other.diagnostics
            && self.debug == other.debug
            && self.netplay_relay_url == other.netplay_relay_url
            && self.room_invite == other.room_invite
            && self.native == other.native
            && self.no_native == other.no_native
            && self.explicit_no_native == other.explicit_no_native
            && self.no_build_first == other.no_build_first
            && self.force_build_first == other.force_build_first
            && self.dynamic_note == other.dynamic_note
            && self.finish_native_build == other.finish_native_build
            && self.trial_start == other.trial_start
            && self.players_game == other.players_game
            && self.may_create_saves_dir == other.may_create_saves_dir
            && self.home_action == other.home_action
            && self.home_notice == other.home_notice
            && self.return_to_home == other.return_to_home
            && self.settings == other.settings
            && self.demo == other.demo
            && self.print_config == other.print_config
            && self.print_build_info == other.print_build_info
            && self.controller_replay == other.controller_replay
            && self.field_replay == other.field_replay
            && self.play_script == other.play_script
            && self.netplay == other.netplay
            && self.room_link == other.room_link
            && self.export_app_identity == other.export_app_identity
            && self.player_paths == other.player_paths
            && self.player_id == other.player_id
            && self.profile_dir == other.profile_dir
            && self.games == other.games
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderKnobs {
    /// The REQUESTED backend. `boot()` may still fall back to `reference` if
    /// construction fails; `stack.rs` names that outcome separately.
    pub backend: RenderBackendKind,
    /// The wgpu backend's launch-time probe policy, passed to
    /// `WgpuBackend::try_new_with_knobs`.
    ///
    /// All seven knobs are `diagnostic`-class, so none has a CLI flag; each
    /// resolves `fn64.toml`'s `[wgpu]` table, then its historic `FN64_*`
    /// variable, then the default. Before task 2.2b the backend read those
    /// seven variables itself at construction, so dropping the environment
    /// rung here would have made seven documented names silently do nothing.
    pub wgpu: fn64_render_wgpu::WgpuKnobs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioKnobs {
    /// `false` is `FN64_NO_AUDIO`: no host output stream is opened.
    pub enabled: bool,
    /// Compatibility knob; `false` only prints that it is ignored.
    pub priority: bool,
    /// Compatibility knob; a value only prints that it is ignored.
    pub priority_join_budget_ms: Option<u32>,
    /// Optional master volume (`0..=1000` permille) from `fn64.toml` `[audio]`.
    pub volume_milli: Option<u16>,
    /// Optional custom soundtrack / music volume (`0..=1000` permille) from `fn64.toml` `[audio]`.
    pub music_volume_milli: Option<u16>,
    /// Optional SFX / guest audio volume (`0..=1000` permille) from `fn64.toml` `[audio]`.
    pub sfx_volume_milli: Option<u16>,
    /// Optional mute state from `fn64.toml` `[audio]`.
    pub muted: Option<bool>,
    /// Optional mute-on-unfocus setting from `fn64.toml` `[audio]`.
    pub mute_on_unfocus: Option<bool>,
    /// Optional soft peak compression setting from `fn64.toml` `[audio]`.
    pub limiter: Option<bool>,
    /// Optional Presentation-only custom audio pack toggle from `fn64.toml` `[audio]`.
    pub audio_pack: Option<bool>,
    /// Optional host audio & display latency preset from `--latency-preset` or `[audio]`.
    pub latency_preset: Option<LatencyPreset>,
}

impl AudioKnobs {
    pub fn volume(&self) -> Option<f32> {
        self.volume_milli.map(|m| f32::from(m) / 1000.0)
    }

    pub fn music_volume(&self) -> Option<f32> {
        self.music_volume_milli.map(|m| f32::from(m) / 1000.0)
    }

    pub fn sfx_volume(&self) -> Option<f32> {
        self.sfx_volume_milli.map(|m| f32::from(m) / 1000.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoKnobs {
    pub solo_screen_crop: Option<fn64_ui::settings::SoloScreenCrop>,
    pub crop_inset_px: Option<u32>,
    pub instant_replay: Option<bool>,
    /// Session override for the HUD visibility saved in video.toml.
    pub hud: Option<bool>,
    /// Session override for the Presentation-only live N64 controller input overlay.
    pub input_overlay: Option<bool>,
    /// Session-only overscan override; `None` keeps the persisted video config.
    pub overscan: Option<u32>,
    /// A session override for the saved game camera choice.
    pub camera: Option<CameraAspect>,
    pub render_scale: Option<RenderResolution>,
    /// A session override for the saved upscale style.
    pub upscale_style: Option<UpscaleStyle>,
    /// A session override for the saved 2D sprite filter.
    pub sprite_filter: Option<SpriteFilter>,
    /// A session override for anisotropic filtering.
    pub anisotropic_filtering: Option<AnisotropicFiltering>,
    /// A session override for texture filter mode.
    pub texture_filter: Option<TextureFilterMode>,
    /// A session override for 32-bit color output & sky debanding.
    pub color_32bit: Option<Color32BitMode>,
    /// A session override for HLE geometry precision.
    pub geometry_precision: Option<GeometryPrecision>,
    /// A session override for the saved presentation MSAA mode.
    pub msaa: Option<MsaaMode>,
    /// A session override for the saved anti-aliasing mode.
    pub anti_aliasing: Option<AntiAliasing>,
    /// A session override for the saved VI de-blur toggle.
    pub vi_deblur: Option<bool>,
    /// A session override for the saved CRT shader mode.
    pub crt: Option<CrtMode>,
    /// A session override for the saved integer scaling toggle.
    pub integer_scale: Option<bool>,
    /// A session override for the saved HDR output mode.
    pub hdr: Option<HdrMode>,
    /// A session override for optional remaster lighting (`off` or `subtle`).
    pub remaster_lighting: Option<RemasterLightingMode>,
    /// A session override for the saved Presentation-only frame rate target.
    pub frame_rate: Option<FrameRateTarget>,
    /// A session override for opt-in guarded 3D motion interpolation.
    pub motion_interpolation: Option<MotionInterpolation>,
    /// A session override for presentation-only True Widescreen 3D.
    pub widescreen_mode: Option<WidescreenMode>,
    /// A session override for the swapchain present mode preference.
    pub present_mode: Option<PresentModePreference>,
    /// Persisted UI density scale (`compact` 1x, `couch` 1.25x, `tv` 1.5x).
    pub ui_scale: Option<fn64_ui::couch::UiScaleMode>,
    /// `None` means `screenshot::resolve_dir`'s own default.
    pub screenshot_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootKnobs {
    /// `__CartRomHandle` BSS address. Defaults to OoT NTSC 1.0's when neither
    /// a compiled `TitleManifest` nor an explicit override supplies one.
    pub cart_handle_vram: u32,
    /// True when `cart_handle_vram` came from CLI, `fn64.toml`, or env rather
    /// than the fallback default.
    pub cart_handle_vram_explicit: bool,
    /// Always-resident linked section count.
    pub resident_sections: usize,
    /// True when `resident_sections` came from CLI, `fn64.toml`, or env rather
    /// than the fallback default.
    pub resident_sections_explicit: bool,
}

impl BootKnobs {
    /// Effective cart handle: manifest-declared value when present (trapping
    /// loudly if an explicit runtime override disagrees), else explicit runtime
    /// override, else default.
    pub fn effective_cart_handle_vram(
        &self,
        manifest: Option<&fn64_boot_harness::TitleManifest>,
    ) -> u32 {
        let explicit = self
            .cart_handle_vram_explicit
            .then_some(self.cart_handle_vram);
        match manifest {
            Some(m) => m
                .resolve_cart_handle_vram(explicit)
                .unwrap_or_else(|err| panic!("fn64: {err}"))
                .unwrap_or(self.cart_handle_vram),
            None => self.cart_handle_vram,
        }
    }

    /// Effective resident section count: manifest-declared value when present
    /// (trapping loudly if an explicit runtime override disagrees), else
    /// explicit runtime override, else default.
    pub fn effective_resident_sections(
        &self,
        manifest: Option<&fn64_boot_harness::TitleManifest>,
    ) -> usize {
        let explicit = self
            .resident_sections_explicit
            .then_some(self.resident_sections);
        match manifest {
            Some(m) => m
                .resolve_resident_sections(explicit)
                .unwrap_or_else(|err| panic!("fn64: {err}"))
                .unwrap_or(self.resident_sections),
            None => self.resident_sections,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticKnobs {
    pub perf_probe: Option<PerfProbe>,
    pub perf_report: Option<PathBuf>,
    /// Raw presented-frame cache mode string; `framebuffer` owns the parse.
    pub present_cache: Option<String>,
    pub frame_dump: Option<PathBuf>,
    pub demo_frames: Option<u64>,
    pub demo_zoom_fill: bool,
    /// The key the headless input-seam self-test presses, if any.
    pub input_probe: Option<String>,
    /// Offscreen field capture is only available with a linked game.
    #[cfg(any(fn64_game_linked, test))]
    pub linked_capture_dir: Option<PathBuf>,
    /// Raw values for the five trace/census sinks, which own their own
    /// validation (an absolute-path rule, a "this requires that" rule, a
    /// bounded parse). They are carried as strings rather than parsed here
    /// **on purpose**: each sink already has a `from_values` seam that its own
    /// tests drive, and re-implementing those rules in `resolve` would put the
    /// same contract in two places for the compiler to let drift. `resolve`
    /// decides WHERE the value comes from; the sink still decides whether it
    /// is legal.
    pub sinks: SinkKnobs,
}

impl DiagnosticKnobs {
    fn linked_capture_requested(&self) -> bool {
        #[cfg(any(fn64_game_linked, test))]
        {
            self.linked_capture_dir.is_some()
        }
        #[cfg(not(any(fn64_game_linked, test)))]
        {
            false
        }
    }
}

/// Raw, unvalidated inputs for the diagnostic sinks. Every field is the string
/// the corresponding `FN64_*` variable used to be read from directly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SinkKnobs {
    pub device_timing_trace: Option<String>,
    pub device_timing_trace_id: Option<String>,
    pub device_trace_scope: Option<String>,
    pub presentation_trace: Option<String>,
    pub presentation_trace_id: Option<String>,
    pub av_sync_cue_id: Option<String>,
    pub av_sync_probe: Option<String>,
    pub av_sync_video_hash: Option<String>,
    pub av_sync_video_occurrence: Option<String>,
    pub av_sync_frame_dump: Option<PathBuf>,
    pub frame_trip: Option<String>,
    pub frame_trip_frames: Option<String>,
    pub pump_census: Option<String>,
    pub pump_census_pumps: Option<String>,
    pub pump_census_sequence: Option<String>,
    pub pump_census_warmup: Option<String>,
    pub audio_underrun_seq: Option<String>,
}

/// Default aligned `__CartRomHandle` address. Override it for a different
/// guest layout. A wrong value aborts boot inside
/// `osCartRomInit`, so this default is a documented starting point, not a
/// guess the shell can make on the player's behalf.
pub const DEFAULT_CART_HANDLE_VRAM: u32 = 0x8000_9EA0;

/// Assume `makerom.ent`, `boot` and `code` are resident.
pub const DEFAULT_RESIDENT_SECTIONS: usize = 3;

/// The lane this binary was actually compiled on.
///
/// Selected by `cfg!(fn64_cpu_runtime)` -- the cfg `build.rs` sets from
/// `FN64_RECOMP` -- so it cannot drift from the bodies that were linked. Same
/// discipline as `stack.rs`'s `RECOMPILER_LANE`, and for the same reason: a
/// runtime read would report what the LAST build was ASKED for, which the
/// environment can change without changing a single instruction in the binary.
pub const COMPILED_RECOMP_LANE: RecompLane = if cfg!(fn64_cpu_runtime) {
    RecompLane::Rs
} else {
    RecompLane::C
};

/// Runtime ROMs boot the cartridge's own kernel and drive the RDP through raw
/// DPC, the lane `wgpu` is proven on; linked builds keep the oracle default.
pub const DEFAULT_RENDER_BACKEND: RenderBackendKind = if crate::stack::RUNTIME_ROM {
    RenderBackendKind::Wgpu
} else {
    RenderBackendKind::Reference
};

impl Default for Knobs {
    fn default() -> Self {
        Knobs {
            standalone: false,
            fullscreen: false,
            quick_launch: None,
            auto_fetch_box_art: None,
            box_art_index_url: None,
            hd_texture_pack: None,
            audio_cli_volume: None,
            audio_cli_muted: None,
            player_paths: None,
            player_id: None,
            rom: None,
            patch: None,
            shard_root: None,
            boot_context: None,
            memory_rules: None,
            no_memory_rules: false,
            mod_profile: None,
            approved_mod_receipt: None,
            expected_rom_sha256: None,
            // Not `RecompLane::default()`: the lane is whatever this binary
            // was compiled with, and there is no such thing as a "default"
            // that differs from it.
            recomp: COMPILED_RECOMP_LANE,
            render: RenderKnobs {
                backend: DEFAULT_RENDER_BACKEND,
                wgpu: fn64_render_wgpu::WgpuKnobs::default(),
            },
            audio: AudioKnobs {
                enabled: true,
                priority: true,
                priority_join_budget_ms: None,
                volume_milli: None,
                music_volume_milli: None,
                sfx_volume_milli: None,
                muted: None,
                mute_on_unfocus: None,
                limiter: None,
                audio_pack: None,
                latency_preset: None,
            },
            video: VideoKnobs {
                hud: None,
                instant_replay: None,
                input_overlay: None,
                solo_screen_crop: None,
                crop_inset_px: None,
                overscan: None,
                camera: None,
                render_scale: None,
                upscale_style: None,
                sprite_filter: None,
                anisotropic_filtering: None,
                texture_filter: None,
                color_32bit: None,
                geometry_precision: None,
                msaa: None,
                anti_aliasing: None,
                vi_deblur: None,
                crt: None,
                integer_scale: None,
                hdr: None,
                remaster_lighting: None,
                frame_rate: None,
                motion_interpolation: None,
                widescreen_mode: None,
                present_mode: None,
                ui_scale: None,
                screenshot_dir: None,
            },
            boot: BootKnobs {
                cart_handle_vram: DEFAULT_CART_HANDLE_VRAM,
                cart_handle_vram_explicit: false,
                resident_sections: DEFAULT_RESIDENT_SECTIONS,
                resident_sections_explicit: false,
            },
            diagnostics: DiagnosticKnobs {
                perf_report: None,
                perf_probe: None,
                present_cache: None,
                frame_dump: None,
                demo_frames: None,
                demo_zoom_fill: false,
                input_probe: None,
                #[cfg(any(fn64_game_linked, test))]
                linked_capture_dir: None,
                sinks: SinkKnobs::default(),
            },
            debug: DebugKnobs::default(),
            netplay_relay_url: DEFAULT_RELAY_URL.to_owned(),
            room_invite: None,
            native: NativeKnobs::default(),
            no_native: false,
            explicit_no_native: false,
            no_build_first: false,
            force_build_first: false,
            dynamic_note: None,
            finish_native_build: false,
            trial_start: false,
            players_game: false,
            may_create_saves_dir: false,
            home_action: HomeAction::ColdBoot,
            home_notice: None,
            return_to_home: false,
            settings: false,
            demo: false,
            print_config: false,
            print_build_info: false,
            controller_replay: None,
            field_replay: None,
            play_script: None,
            netplay: None,
            room_link: None,
            export_app_identity: None,
            profile_dir: None,
            games: BTreeMap::new(),
            video_cli_overrides: VideoKnobs {
                hud: None,
                instant_replay: None,
                input_overlay: None,
                solo_screen_crop: None,
                crop_inset_px: None,
                overscan: None,
                camera: None,
                render_scale: None,
                upscale_style: None,
                sprite_filter: None,
                anisotropic_filtering: None,
                texture_filter: None,
                color_32bit: None,
                geometry_precision: None,
                msaa: None,
                anti_aliasing: None,
                vi_deblur: None,
                crt: None,
                integer_scale: None,
                hdr: None,
                remaster_lighting: None,
                frame_rate: None,
                motion_interpolation: None,
                widescreen_mode: None,
                present_mode: None,
                ui_scale: None,
                screenshot_dir: None,
            },
            audio_cli_latency_preset: None,
            config_source_path: None,
            #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
            qualify_motion: None,
        }
    }
}

/// The spellings `FN64_HUD`, `FN64_DEMO_ZOOM_FILL` and friends have always
/// accepted. Preserved EXACTLY: this is a compatibility layer, and a script
/// that said `FN64_HUD=on` must keep meaning what it meant.
fn truthy(raw: &str) -> bool {
    matches!(raw.trim(), "1" | "true" | "on")
}

impl Knobs {
    /// Resolve one configuration from the three sources plus the defaults.
    ///
    /// `env` is injected rather than read directly so tests never mutate the
    /// process environment -- see the module docs. `main` passes
    /// [`process_env`].
    pub fn resolve(
        cli: Cli,
        file: Option<FileConfig>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Self {
        Self::resolve_with_os_env(cli, file, &env, |name| {
            env(name).map(std::ffi::OsString::from)
        })
    }

    /// [`Self::resolve`] with a separate lookup for path-valued variables, so
    /// a non-UTF-8 path survives. `main` passes [`process_env_os`].
    pub fn resolve_with_os_env(
        cli: Cli,
        file: Option<FileConfig>,
        env: impl Fn(&str) -> Option<String>,
        env_os: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Self {
        Self::try_resolve_with_os_env(cli, file, env, env_os)
            .unwrap_or_else(|error| panic!("invalid netplay configuration: {error}"))
    }

    fn try_resolve_with_os_env(
        cli: Cli,
        file: Option<FileConfig>,
        env: impl Fn(&str) -> Option<String>,
        #[cfg_attr(
            not(any(fn64_game_linked, test, feature = "motion-qualification")),
            allow(unused_variables)
        )]
        env_os: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Result<Self, NetplayConfigError> {
        let mut file = file.unwrap_or_default();
        let mut cli = cli;
        if let Some(preset) = cli.preset.or(file.preset) {
            preset.apply(&mut cli);
        }
        let quick_launch = match cli.home_action {
            Some(HomeAction::ColdBoot | HomeAction::ManageSaves) => Some(false),
            _ => cli.quick_launch.or(file.quick_launch),
        };
        let relay_url = file
            .netplay
            .as_mut()
            .and_then(|netplay| netplay.relay_url.take());
        let session = file
            .netplay
            .filter(|netplay| netplay.session != NetplayCliRaw::default());
        let netplay = cli
            .netplay
            .resolve(session.map(|netplay| netplay.session))?;
        let default = Knobs::default();

        // One helper per shape. Each reads exactly the precedence the module
        // docs promise: flag, file, env, default -- and each `?`-chain stops
        // at the first source that supplied a value, so an env var set to a
        // value the parser rejects falls through to the default rather than
        // aborting a run that never asked for it.
        let env_str = |name: &str| env(name).filter(|value| !value.is_empty());

        let returning_to_home = cli.return_to_home || cli.home_notice.is_some();

        let cli_switches_configured_rom = cli
            .rom
            .as_ref()
            .zip(file.rom.as_ref())
            .is_some_and(|(cli_rom, file_rom)| cli_rom != file_rom);

        // The bare `ROM` is the LAST rung, after `FN64_ROM`: it is what the
        // build-time intake contract has always used (build.rs,
        // examples/oot-boot, every runner script), so dropping it would break
        // every existing invocation, but it is also an unprefixed name in a
        // shared namespace and so should lose to the prefixed one.
        // An explicit return-to-Home relaunch (`--home-notice`) must never
        // inherit a ROM from `fn64.toml`, `FN64_ROM`, or `ROM`, or a boot
        // fault under `quick-launch = true` would loop back into `game::run`.
        let rom = if returning_to_home {
            None
        } else {
            cli.rom
                .or(file.rom)
                .or_else(|| env_str("FN64_ROM").map(PathBuf::from))
                .or_else(|| env_str("ROM").map(PathBuf::from))
                .or(default.rom)
        };

        // Strictly CLI > fn64.toml > default (no environment-variable path).
        // `--no-patch` suppresses any `patch` in `fn64.toml`, overriding a
        // configured `file.rom` with a different CLI `--rom` drops `file.patch`,
        // and an explicit CLI `--mod-profile` suppresses inherited `file.patch`
        // (while an explicit CLI `--patch` + `--mod-profile` stays visible so
        // `check_launch_mode` rejects the combination loudly).
        let explicit_cli_mod_profile = cli.mod_profile.is_some();
        let patch = if returning_to_home || cli.no_patch {
            None
        } else if cli.patch.is_some() {
            cli.patch
        } else if cli_switches_configured_rom || explicit_cli_mod_profile {
            None
        } else {
            file.patch.or(default.patch)
        };

        let shard_root = cli
            .shard_root
            .or(file.shard_root)
            .or_else(|| env_str("FN64_SHARD_ROOT").map(PathBuf::from))
            .or(default.shard_root);

        let boot_context = cli
            .boot_context
            .or(file.boot_context)
            .or_else(|| env_str("FN64_BOOT_CONTEXT").map(PathBuf::from))
            .or(default.boot_context);

        // NOT resolved by precedence, deliberately: the lane is a COMPILE-TIME
        // fact. `build.rs` reads `FN64_RECOMP` and sets `cfg(fn64_cpu_runtime)`
        // from it, which decides which bodies are linked into this binary --
        // by the time any flag could be parsed, the answer is already baked in
        // and unchangeable. So `--recomp` is an ASSERTION, and a mismatch is a
        // loud failure. Reporting a request here would let `--print-config`
        // claim `rs` for a binary running the C lane, which is precisely the
        // "a session running the C lane looked exactly like one running the
        // Rust lane" confusion stack.rs exists to have ended.
        let recomp = COMPILED_RECOMP_LANE;
        // An EXPLICIT claim -- a flag someone typed, or a key someone wrote
        // into fn64.toml -- is a hard error when it disagrees: the user stated
        // something about this binary that is false, and continuing would run
        // the other lane while they believe otherwise.
        if let Some(claimed) = cli.recomp.or(file.recomp) {
            assert_eq!(
                claimed,
                recomp,
                "fn64: --recomp {} was asked for, but this binary was BUILT on the {} lane. \
                 The lane is fixed at compile time (build.rs reads FN64_RECOMP); rebuild with \
                 FN64_RECOMP={} to change it.",
                claimed.as_str(),
                recomp.as_str(),
                claimed.as_str(),
            );
        } else if let Some(inherited) = env_str("FN64_RECOMP").and_then(|v| RecompLane::parse(&v)) {
            // An INHERITED value is ambient state, not a claim. `FN64_RECOMP`
            // is exported by documented workflows (docs/FAST-LOOP.md) and by
            // the build itself, so a shell launched from that same session
            // legitimately sees a value that no longer describes the binary
            // it is running. Panicking on it would break those workflows to
            // punish the user for an environment they were told to set. Warn
            // once, naming the lane that actually applies, and continue.
            if inherited != recomp {
                eprintln!(
                    "[fn64-shell] WARNING: FN64_RECOMP={} is set, but this binary was BUILT on \
                     the {} lane -- the inherited value is ignored (the lane is fixed at compile \
                     time). Pass --recomp {} to assert the lane, or rebuild with FN64_RECOMP={}.",
                    inherited.as_str(),
                    recomp.as_str(),
                    recomp.as_str(),
                    inherited.as_str(),
                );
            }
        }

        let backend = cli
            .render
            .or(file.render)
            .or_else(|| env_str("FN64_RENDER").and_then(|v| RenderBackendKind::parse(&v)))
            .unwrap_or(default.render.backend);

        // `--no-audio` and `--hud` are `bool` flags, not `Option<bool>`: clap
        // cannot express "absent" for a bare flag. Absent therefore means
        // "defer", and the flag can only turn the setting ON. That is the
        // right shape for both -- neither has a plausible "force it off past
        // an fn64.toml that turned it on" use, and adding `--no-hud` for
        // symmetry would be an abstraction nothing asked for.
        let audio_enabled = if cli.no_audio {
            false
        } else {
            file.audio
                .enabled
                .or_else(|| env("FN64_NO_AUDIO").map(|_| false))
                .unwrap_or(default.audio.enabled)
        };

        let audio_priority = cli
            .audio_priority
            .or(file.audio.priority)
            // Historic spelling: any value other than "0" enables it.
            .or_else(|| env_str("FN64_AUDIO_PRIORITY").map(|value| value != "0"))
            .unwrap_or(default.audio.priority);

        let audio_priority_join_budget_ms = cli
            .audio_priority_join_budget_ms
            .or(file.audio.priority_join_budget_ms)
            .or_else(|| {
                env_str("FN64_AUDIO_PRIORITY_JOIN_BUDGET_MS").and_then(|v| v.trim().parse().ok())
            })
            .or(default.audio.priority_join_budget_ms);

        let parse_unit_milli = |raw: Option<f32>, key: &str| -> Option<u16> {
            raw.and_then(|v| {
                if v.is_finite() {
                    Some((v.clamp(0.0, 1.0) * 1000.0).round() as u16)
                } else {
                    eprintln!("[fn64-shell] ignoring non-finite [audio].{key} ({v:?}) in fn64.toml");
                    None
                }
            })
        };
        let audio_volume_milli = cli
            .volume
            .map(|v| u16::from(v) * 10)
            .or_else(|| parse_unit_milli(file.audio.volume, "volume"));
        let audio_music_volume_milli = parse_unit_milli(file.audio.music_volume, "music-volume");
        let audio_sfx_volume_milli = parse_unit_milli(file.audio.sfx_volume, "sfx-volume");

        let cli_hud = if cli.hud {
            Some(true)
        } else {
            env_str("FN64_HUD").map(|v| truthy(&v))
        };
        let hud = if cli.hud {
            Some(true)
        } else {
            file.video
                .hud
                .or_else(|| env_str("FN64_HUD").map(|v| truthy(&v)))
        };

        let cli_overscan = cli
            .overscan
            .or_else(|| env_str("FN64_OVERSCAN").and_then(|v| v.trim().parse().ok()));
        let overscan = cli
            .overscan
            .or(file.video.overscan)
            .or_else(|| env_str("FN64_OVERSCAN").and_then(|v| v.trim().parse().ok()))
            .or(default.video.overscan);

        let cli_screenshot_dir = cli
            .screenshot_dir
            .clone()
            .or_else(|| env_str("FN64_SCREENSHOT_DIR").map(PathBuf::from));
        let screenshot_dir = cli
            .screenshot_dir
            .or(file.video.screenshot_dir)
            .or_else(|| env_str("FN64_SCREENSHOT_DIR").map(PathBuf::from))
            .or(default.video.screenshot_dir);

        // Hex, with or without an `0x` prefix. A malformed value is a LOUD
        // failure everywhere it can be: the old code panicked, and a silently
        // defaulted cart handle aborts boot much later inside `osCartRomInit`
        // with a symptom that names nothing.
        let cart_handle_override = cli
            .cart_handle_vram
            .or(file.boot.cart_handle_vram)
            .or_else(|| env_str("FN64_CART_HANDLE_VRAM"))
            .map(|raw| {
                u32::from_str_radix(raw.trim().trim_start_matches("0x"), 16).unwrap_or_else(|_| {
                    panic!("cart-handle-vram must be a hex vram address, got {raw:?}")
                })
            });
        let cart_handle_vram_explicit = cart_handle_override.is_some();
        let cart_handle_vram = cart_handle_override.unwrap_or(default.boot.cart_handle_vram);

        let resident_sections_override = cli
            .resident_sections
            .or(file.boot.resident_sections)
            .or_else(|| {
                env_str("FN64_RESIDENT_SECTIONS").map(|raw| {
                    raw.trim().parse().unwrap_or_else(|_| {
                        panic!("resident-sections must be a count, got {raw:?}")
                    })
                })
            });
        let resident_sections_explicit = resident_sections_override.is_some();
        let resident_sections =
            resident_sections_override.unwrap_or(default.boot.resident_sections);

        let present_cache = cli
            .present_cache
            .or(file.diagnostics.present_cache)
            .or_else(|| env_str("FN64_PRESENT_CACHE"))
            .or(default.diagnostics.present_cache);

        let frame_dump = cli
            .frame_dump
            .or(file.diagnostics.frame_dump)
            .or_else(|| env_str("FN64_FRAME_DUMP").map(PathBuf::from))
            .or(default.diagnostics.frame_dump);

        let demo_frames = cli
            .demo_frames
            .or(file.diagnostics.demo_frames)
            .or_else(|| env_str("FN64_DEMO_FRAMES").and_then(|v| v.trim().parse().ok()))
            .or(default.diagnostics.demo_frames);

        let demo_zoom_fill = if cli.demo_zoom_fill {
            true
        } else {
            file.diagnostics
                .demo_zoom_fill
                // Deliberately NOT `truthy`: this variable has always rejected
                // anything but exactly "0" or "1" with a panic (demo.rs's old
                // match arms), and loosening it here would silently accept a
                // typo that used to be caught. Preserved verbatim.
                .or_else(|| {
                    env_str("FN64_DEMO_ZOOM_FILL").map(|value| match value.as_str() {
                        "0" => false,
                        "1" => true,
                        other => {
                            panic!("FN64_DEMO_ZOOM_FILL must be exactly 0 or 1, got {other:?}")
                        }
                    })
                })
                .unwrap_or(default.diagnostics.demo_zoom_fill)
        };

        let input_probe = if cli.controller_replay.is_some() || cli.play_script.is_some() {
            // A requested playthrough takes precedence over a saved headless input probe.
            None
        } else {
            cli.input_probe
                .or(file.diagnostics.input_probe)
                .or_else(|| env_str("FN64_INPUT_PROBE"))
                .or(default.diagnostics.input_probe)
        };

        #[cfg(any(fn64_game_linked, test))]
        let linked_capture_dir = cli
            .frame_capture_dir
            .or(file.diagnostics.frame_capture_dir)
            .or_else(|| {
                env_os("FN64_FRAME_CAPTURE_DIR")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            })
            .or(default.diagnostics.linked_capture_dir);

        // The trace/census sinks. No flags and no `fn64.toml` keys: these are
        // set by gate harnesses and capture scripts that already spell them as
        // environment variables, and inventing sixteen flags nobody asked for
        // would be the speculative surface the plan forbids. What matters for
        // this task is that the READS move here -- the shell's own modules no
        // longer touch the process environment, and part b can add flags to
        // any of these without hunting for the read site.
        let sinks = SinkKnobs {
            device_timing_trace: env("FN64_DEVICE_TIMING_TRACE"),
            device_timing_trace_id: env("FN64_DEVICE_TIMING_TRACE_ID"),
            device_trace_scope: env("FN64_DEVICE_TRACE_SCOPE"),
            presentation_trace: env("FN64_PRESENTATION_TRACE"),
            presentation_trace_id: env("FN64_PRESENTATION_TRACE_ID"),
            av_sync_cue_id: env("FN64_AV_SYNC_CUE_ID"),
            av_sync_probe: env("FN64_AV_SYNC_PROBE"),
            av_sync_video_hash: env("FN64_AV_SYNC_VIDEO_HASH"),
            av_sync_video_occurrence: env("FN64_AV_SYNC_VIDEO_OCCURRENCE"),
            av_sync_frame_dump: env("FN64_AV_SYNC_FRAME_DUMP").map(PathBuf::from),
            frame_trip: env("FN64_FRAME_TRIP"),
            frame_trip_frames: env("FN64_FRAME_TRIP_FRAMES"),
            pump_census: env("FN64_PUMP_CENSUS"),
            pump_census_pumps: env("FN64_PUMP_CENSUS_PUMPS"),
            pump_census_sequence: env("FN64_PUMP_CENSUS_SEQUENCE"),
            pump_census_warmup: env("FN64_PUMP_CENSUS_WARMUP"),
            audio_underrun_seq: env("FN64_AUDIO_UNDERRUN_SEQ"),
        };

        // `fn64-render-wgpu`'s seven probe knobs. No flags -- they are all
        // `diagnostic`-class -- but a `[wgpu]` file key and an environment
        // rung each, because the backend used to read these exact names
        // itself and the plan keeps `FN64_*` working for one release.
        //
        // The parsing is the deleted helpers' parsing, verbatim. `env_exact_one`
        // accepted ONLY "0" or "1" and panicked on anything else; loosening it
        // here would silently accept a typo that used to be caught, and a
        // diagnostic knob that quietly reads as "off" is worse than one that
        // refuses to start, because the run still produces plausible output.
        let wgpu_exact_one = |name: &'static str| -> Option<bool> {
            env_str(name).map(|value| match value.as_str() {
                "0" => false,
                "1" => true,
                other => panic!("{name} must be exactly 0 or 1, got {other:?}"),
            })
        };
        let dpc_readback_override = file
            .wgpu
            .dpc_readback_mode
            .map(fn64_render_wgpu::DpcReadbackMode::from);
        let wgpu_default = fn64_render_wgpu::WgpuKnobs::default();
        let wgpu = fn64_render_wgpu::WgpuKnobs {
            gpu_triangle_draw: file
                .wgpu
                .gpu_triangle_draw
                .or_else(|| wgpu_exact_one("FN64_GPU_TRIANGLE_DRAW"))
                .unwrap_or(wgpu_default.gpu_triangle_draw),
            diagnostic_tmem_projection: file
                .wgpu
                .diagnostic_tmem_projection
                .or_else(|| wgpu_exact_one("FN64_DIAGNOSTIC_TMEM_PROJECTION"))
                .unwrap_or(wgpu_default.diagnostic_tmem_projection),
            compute_raster_probe: file
                .wgpu
                .compute_raster_probe
                .or_else(|| wgpu_exact_one("FN64_COMPUTE_RASTER_PROBE"))
                .unwrap_or(wgpu_default.compute_raster_probe),
            compute_raster_chain_probe: file
                .wgpu
                .compute_raster_chain_probe
                .or_else(|| wgpu_exact_one("FN64_COMPUTE_RASTER_CHAIN_PROBE"))
                .unwrap_or(wgpu_default.compute_raster_chain_probe),
            compute_raster_replace: file
                .wgpu
                .compute_raster_replace
                .or_else(|| wgpu_exact_one("FN64_COMPUTE_RASTER_REPLACE"))
                .unwrap_or(wgpu_default.compute_raster_replace),
            raw_dpc_task_compute: file
                .wgpu
                .raw_dpc_task_compute
                .or_else(|| wgpu_exact_one("FN64_RAW_DPC_TASK_COMPUTE"))
                .unwrap_or(wgpu_default.raw_dpc_task_compute),
            // The one `env_default_one` knob: same "0"/"1"-or-panic parsing,
            // but ABSENT means true. The default it falls through to is
            // `WgpuKnobs::default()`'s `true`, so the two agree by
            // construction rather than by a repeated literal.
            raw_dpc_task_cpu_color_batch: file
                .wgpu
                .raw_dpc_task_cpu_color_batch
                .or_else(|| wgpu_exact_one("FN64_RAW_DPC_TASK_CPU_COLOR_BATCH"))
                .unwrap_or(wgpu_default.raw_dpc_task_cpu_color_batch),
            dpc_readback_mode: dpc_readback_override.unwrap_or(wgpu_default.dpc_readback_mode),
        };

        let mut games = FileConfig::normalized_games(file.game, true);
        for entry in games.values_mut() {
            // CLI flags beat `[game.<sha256>]` overrides, which in turn beat
            // global `[video]`. Clearing CLI-overridden fields on per-game
            // entries lets `video_for_game` apply `game.or(video)` cleanly.
            if cli.camera.is_some() {
                entry.camera = None;
            }
            if cli.render_scale.is_some() {
                entry.render_scale = None;
            }
            if cli.upscale_style.is_some() {
                entry.upscale_style = None;
            }
            if cli.sprite_filter.is_some() {
                entry.sprite_filter = None;
            }
            if cli.anisotropic_filtering.is_some() {
                entry.anisotropic_filtering = None;
            }
            if cli.texture_filter.is_some() {
                entry.texture_filter = None;
            }
            if cli.color_32bit.is_some() {
                entry.color_32bit = None;
            }
            if cli.geometry_precision.is_some() {
                entry.geometry_precision = None;
            }
            if cli.msaa.is_some() {
                entry.msaa = None;
            }
            if cli.anti_aliasing.is_some() {
                entry.anti_aliasing = None;
            }
            if cli.vi_deblur.is_some() {
                entry.vi_deblur = None;
            }
            if cli.crt.is_some() {
                entry.crt = None;
            }
            if cli.integer_scale.is_some() {
                entry.integer_scale = None;
            }
            if cli.hdr.is_some() {
                entry.hdr = None;
            }
            if cli.remaster_lighting.is_some() {
                entry.remaster_lighting = None;
            }
            if cli.frame_rate.is_some() {
                entry.frame_rate = None;
            }
            if cli.motion_interpolation.is_some() {
                entry.motion_interpolation = None;
            }
            if cli.widescreen_mode.is_some() {
                entry.widescreen_mode = None;
            }
            if cli.overscan.is_some() {
                entry.overscan = None;
            }
        }
        games.retain(|_, entry| !entry.is_empty());

        let memory_rules = if returning_to_home || cli.no_memory_rules {
            None
        } else if cli.memory_rules.is_some() {
            cli.memory_rules
        } else if cli_switches_configured_rom || explicit_cli_mod_profile {
            None
        } else {
            file.memory_rules
        };

        let mod_profile = if returning_to_home || cli.no_mod_profile {
            None
        } else if cli.mod_profile.is_some() {
            cli.mod_profile
        } else if cli_switches_configured_rom {
            None
        } else {
            file.mod_profile
        };

        let approved_mod_receipt = if returning_to_home || cli.no_mod_profile {
            None
        } else {
            cli.approved_mod_receipt
        };

        Ok(Knobs {
            standalone: cli.standalone,
            fullscreen: cli.fullscreen || file.fullscreen.unwrap_or(false),
            quick_launch,
            auto_fetch_box_art: cli.auto_fetch_box_art.or(file.auto_fetch_box_art),
            box_art_index_url: cli.box_art_index_url.or(file.box_art_index_url),
            hd_texture_pack: cli.hd_texture_pack.or(file.hd_texture_pack),
            audio_cli_volume: cli.volume,
            audio_cli_muted: cli.muted,
            player_paths: None,
            player_id: cli.player_id,
            rom,
            patch,
            shard_root,
            boot_context,
            memory_rules,
            no_memory_rules: cli.no_memory_rules,
            mod_profile,
            approved_mod_receipt,
            expected_rom_sha256: cli.expected_rom_sha256,
            recomp,
            render: RenderKnobs { backend, wgpu },
            audio: AudioKnobs {
                enabled: audio_enabled,
                priority: audio_priority,
                priority_join_budget_ms: audio_priority_join_budget_ms,
                volume_milli: audio_volume_milli,
                music_volume_milli: audio_music_volume_milli,
                sfx_volume_milli: audio_sfx_volume_milli,
                muted: cli.muted.or(file.audio.muted),
                mute_on_unfocus: file.audio.mute_on_unfocus,
                limiter: file.audio.limiter,
                audio_pack: file.audio.audio_pack,
                latency_preset: cli.latency_preset.or(file.audio.latency_preset),
            },
            video: VideoKnobs {
                hud,
                instant_replay: cli.instant_replay.or(file.video.instant_replay),
                input_overlay: cli.input_overlay.or(file.video.input_overlay),
                solo_screen_crop: cli.solo_screen_crop.or(file.video.solo_screen_crop),
                crop_inset_px: cli.crop_inset_px.or(file.video.crop_inset_px),
                overscan,
                camera: cli.camera.or(file.video.camera),
                render_scale: cli.render_scale.or(file.video.render_scale),
                upscale_style: cli.upscale_style.or(file.video.upscale_style),
                sprite_filter: cli.sprite_filter.or(file.video.sprite_filter),
                anisotropic_filtering: cli
                    .anisotropic_filtering
                    .or(file.video.anisotropic_filtering),
                texture_filter: cli.texture_filter.or(file.video.texture_filter),
                color_32bit: cli.color_32bit.or(file.video.color_32bit),
                geometry_precision: cli.geometry_precision.or(file.video.geometry_precision),
                msaa: cli.msaa.or(file.video.msaa),
                anti_aliasing: cli.anti_aliasing.or(file.video.anti_aliasing),
                vi_deblur: cli.vi_deblur.or(file.video.vi_deblur),
                crt: cli.crt.or(file.video.crt),
                integer_scale: cli.integer_scale.or(file.video.integer_scale),
                hdr: cli.hdr.or(file.video.hdr),
                remaster_lighting: cli.remaster_lighting.or(file.video.remaster_lighting),
                frame_rate: cli.frame_rate.or(file.video.frame_rate),
                motion_interpolation: cli
                    .motion_interpolation
                    .or(file.video.motion_interpolation),
                widescreen_mode: cli.widescreen_mode.or(file.video.widescreen_mode),
                present_mode: cli.present_mode.or(file.video.present_mode),
                ui_scale: file.video.ui_scale,
                screenshot_dir,
            },
            boot: BootKnobs {
                cart_handle_vram,
                cart_handle_vram_explicit,
                resident_sections,
                resident_sections_explicit,
            },
            diagnostics: DiagnosticKnobs {
                perf_report: cli.perf_report,
                perf_probe: cli.perf_probe,
                present_cache,
                frame_dump,
                demo_frames,
                demo_zoom_fill,
                input_probe,
                #[cfg(any(fn64_game_linked, test))]
                linked_capture_dir,
                sinks,
            },
            debug: DebugKnobs {
                isviewer: cli.isviewer,
                ui: cli.debug_ui || file.debug.ui.unwrap_or(default.debug.ui),
                dump_textures: cli.dump_textures.is_some()
                    || file.debug.dump_textures.unwrap_or(default.debug.dump_textures),
                rt64_dump_dir: cli.dump_textures.flatten(),
                watch_textures: cli.watch_textures,
                hd_textures: cli
                    .hd_textures
                    .or(file.debug.hd_textures)
                    .unwrap_or(default.debug.hd_textures),
                #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
                record_controller_pak: cli.record_controller_pak,
                record_flight: cli.record_flight.or(file.debug.record_flight),
                replay_flight: cli.replay_flight.or(file.debug.replay_flight),
                export_video: cli.export_video.or(file.debug.export_video),
                export_video_max_fields: cli
                    .export_video_max_fields
                    .or(file.debug.export_video_max_fields),
                ffmpeg_bin: cli.ffmpeg_bin.or(file.debug.ffmpeg_bin),
            },
            netplay_relay_url: cli
                .relay_url
                .or(relay_url)
                .unwrap_or(default.netplay_relay_url),
            room_invite: cli.room_invite,
            native: NativeKnobs {
                automatic: file.native.automatic.unwrap_or(default.native.automatic),
                beside_game: file.native.beside_game.unwrap_or(default.native.beside_game),
                play_while_building: file
                    .native
                    .play_while_building
                    .unwrap_or(default.native.play_while_building),
                concurrency: file.native.concurrency.unwrap_or(default.native.concurrency),
            },
            no_native: cli.no_native,
            explicit_no_native: cli.no_native,
            no_build_first: cli.no_build_first,
            force_build_first: cli.build_first,
            dynamic_note: None,
            finish_native_build: cli.finish_native_build,
            trial_start: cli.trial_start,
            players_game: cli.players_game || quick_launch == Some(true),
            may_create_saves_dir: cli.direct_play
                || cli.standalone
                || (!cli.players_game && quick_launch == Some(true)),
            home_action: cli.home_action.unwrap_or_default(),
            home_notice: cli.home_notice,
            return_to_home: cli.return_to_home,
            settings: cli.settings,
            demo: cli.demo,
            print_config: cli.print_config,
            print_build_info: cli.print_build_info,
            controller_replay: cli.controller_replay,
            field_replay: cli
                .field_replay
                .zip(cli.field_record)
                .map(|(input, output)| FieldReplayPaths { input, output }),
            play_script: cli
                .play_script
                .map(|script| crate::play_script::PlayScriptKnobs {
                    script,
                    report: cli.play_report,
                    fields: cli.fields,
                    play_window_start: cli.play_window_start,
                    pin_fields: cli.play_pin_fields.map_or_else(Vec::new, |list| list.0),
                }),
            netplay,
            room_link: cli.room_link,
            export_app_identity: cli.export_app_identity,
            profile_dir: cli.profile_dir,
            games,
            video_cli_overrides: VideoKnobs {
                hud: cli_hud,
                instant_replay: cli.instant_replay,
                input_overlay: cli.input_overlay,
                solo_screen_crop: cli.solo_screen_crop,
                crop_inset_px: cli.crop_inset_px,
                overscan: cli_overscan,
                camera: cli.camera,
                render_scale: cli.render_scale,
                upscale_style: cli.upscale_style,
                sprite_filter: cli.sprite_filter,
                anisotropic_filtering: cli.anisotropic_filtering,
                texture_filter: cli.texture_filter,
                color_32bit: cli.color_32bit,
                geometry_precision: cli.geometry_precision,
                msaa: cli.msaa,
                anti_aliasing: cli.anti_aliasing,
                vi_deblur: cli.vi_deblur,
                crt: cli.crt,
                integer_scale: cli.integer_scale,
                hdr: cli.hdr,
                remaster_lighting: cli.remaster_lighting,
                frame_rate: cli.frame_rate,
                motion_interpolation: cli.motion_interpolation,
                widescreen_mode: cli.widescreen_mode,
                present_mode: cli.present_mode,
                ui_scale: None,
                screenshot_dir: cli_screenshot_dir,
            },
            audio_cli_latency_preset: cli.latency_preset,
            config_source_path: None,
            #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
            qualify_motion: cli.qualify_motion.map(|mode| {
                let rates = cli
                    .qualify_motion_rates
                    .as_deref()
                    .map(|raw| {
                        raw.split(',')
                            .filter_map(|s| s.trim().parse::<u32>().ok())
                            .collect::<Vec<_>>()
                    })
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| vec![20, 30, 60, 25, 50]);
                QualifyMotionCli {
                    mode,
                    out_dir: cli
                        .qualify_motion_out
                        .unwrap_or_else(|| PathBuf::from(".")),
                    rates,
                    fields: cli.qualify_motion_fields.unwrap_or(600),
                    slice: cli.qualify_motion_slice.unwrap_or(1),
                    scale: cli.qualify_motion_scale.unwrap_or(2),
                    samples: cli.qualify_motion_samples.unwrap_or(1),
                    hz: cli.qualify_motion_hz.unwrap_or(120),
                    runs: cli.qualify_motion_runs.unwrap_or(3),
                    ssh_session: env_os("SSH_CONNECTION")
                        .is_some_and(|value| !is_local_connection_marker(&value)),
                }
            }),
        })
    }

    /// Resolve effective video knobs for a specific ROM SHA-256, applying
    /// precedence `CLI > [game.<sha256>] > global [video]`.
    pub fn video_for_game(&self, rom_sha256: &str) -> VideoKnobs {
        let Some(game) = self.games.get(rom_sha256) else {
            return self.video.clone();
        };
        VideoKnobs {
            hud: self.video.hud,
            instant_replay: self.video.instant_replay,
            input_overlay: self.video.input_overlay,
            solo_screen_crop: self.video.solo_screen_crop,
            crop_inset_px: self.video.crop_inset_px,
            overscan: game.overscan.or(self.video.overscan),
            camera: game.camera.or(self.video.camera),
            render_scale: game.render_scale.or(self.video.render_scale),
            upscale_style: game.upscale_style.or(self.video.upscale_style),
            sprite_filter: game.sprite_filter.or(self.video.sprite_filter),
            anisotropic_filtering: game
                .anisotropic_filtering
                .or(self.video.anisotropic_filtering),
            texture_filter: game.texture_filter.or(self.video.texture_filter),
            color_32bit: game.color_32bit.or(self.video.color_32bit),
            geometry_precision: game.geometry_precision.or(self.video.geometry_precision),
            msaa: game.msaa.or(self.video.msaa),
            anti_aliasing: game.anti_aliasing.or(self.video.anti_aliasing),
            vi_deblur: game.vi_deblur.or(self.video.vi_deblur),
            crt: game.crt.or(self.video.crt),
            integer_scale: game.integer_scale.or(self.video.integer_scale),
            hdr: game.hdr.or(self.video.hdr),
            remaster_lighting: game.remaster_lighting.or(self.video.remaster_lighting),
            frame_rate: game.frame_rate.or(self.video.frame_rate),
            motion_interpolation: game
                .motion_interpolation
                .or(self.video.motion_interpolation),
            widescreen_mode: game.widescreen_mode.or(self.video.widescreen_mode),
            present_mode: self.video.present_mode,
            ui_scale: self.video.ui_scale,
            screenshot_dir: self.video.screenshot_dir.clone(),
        }
    }

    /// Session-only video overrides for `rom_sha256`.
    ///
    /// When the loaded `fn64.toml` is the user's own profile config
    /// (`<profile_config_dir>/fn64.toml`), `VideoConfig::load_in` has already
    /// loaded its `[video]` and `[game.<sha256>]` fields as editable persisted
    /// preferences, so ONLY CLI flags / `FN64_*` env vars act as session
    /// overrides (preventing saved settings from freezing across launches).
    /// When an external `--config` or shard-root `fn64.toml` was loaded, its
    /// values apply as session overrides without overwriting the user's profile.
    pub fn session_video_overrides_for_game(
        &self,
        rom_sha256: &str,
        profile_config_dir: Option<&Path>,
    ) -> VideoKnobs {
        let own_profile_toml = profile_config_dir
            .map(|dir| dir.join("fn64.toml"))
            .or_else(|| {
                crate::video_config::VideoConfig::config_dir().map(|d| d.join("fn64.toml"))
            });
        let loaded_from_own_profile = match (&self.config_source_path, &own_profile_toml) {
            (None, _) => true,
            (Some(loaded), Some(own)) => loaded == own,
            (Some(_), None) => false,
        };
        if loaded_from_own_profile {
            let mut overrides = self.video_cli_overrides.clone();
            // Per-game `[game.<sha>]` overrides for fields not owned by
            // `VideoConfig::game_*` (upscale_style, sprite_filter, anti_aliasing,
            // overscan) still layer over global `[video]` when set in fn64.toml.
            if let Some(game) = self.games.get(rom_sha256) {
                overrides.upscale_style = overrides.upscale_style.or(game.upscale_style);
                overrides.sprite_filter = overrides.sprite_filter.or(game.sprite_filter);
                overrides.anisotropic_filtering = overrides
                    .anisotropic_filtering
                    .or(game.anisotropic_filtering);
                overrides.texture_filter = overrides.texture_filter.or(game.texture_filter);
                overrides.color_32bit = overrides.color_32bit.or(game.color_32bit);
                overrides.geometry_precision =
                    overrides.geometry_precision.or(game.geometry_precision);
                overrides.msaa = overrides.msaa.or(game.msaa);
                overrides.anti_aliasing = overrides.anti_aliasing.or(game.anti_aliasing);
                overrides.vi_deblur = overrides.vi_deblur.or(game.vi_deblur);
                overrides.crt = overrides.crt.or(game.crt);
                overrides.integer_scale = overrides.integer_scale.or(game.integer_scale);
                overrides.hdr = overrides.hdr.or(game.hdr);
                overrides.remaster_lighting =
                    overrides.remaster_lighting.or(game.remaster_lighting);
                overrides.frame_rate = overrides.frame_rate.or(game.frame_rate);
                overrides.motion_interpolation = overrides
                    .motion_interpolation
                    .or(game.motion_interpolation);
                overrides.widescreen_mode = overrides.widescreen_mode.or(game.widescreen_mode);
                overrides.overscan = overrides.overscan.or(game.overscan);
            }
            overrides
        } else {
            self.video_for_game(rom_sha256)
        }
    }

    /// Session-only audio presentation overrides from an external `--config`
    /// or shard-root `fn64.toml`. Returns `AudioOverrides::default()` when
    /// `fn64.toml` was loaded from the user's own profile config directory
    /// (already owned by `AudioConfig::load_in`).
    pub fn session_audio_overrides(
        &self,
        profile_config_dir: Option<&Path>,
    ) -> crate::audio_config::AudioOverrides {
        let own_profile_toml = profile_config_dir
            .map(|dir| dir.join("fn64.toml"))
            .or_else(|| {
                crate::video_config::VideoConfig::config_dir().map(|d| d.join("fn64.toml"))
            });
        let loaded_from_own_profile = match (&self.config_source_path, &own_profile_toml) {
            (None, _) => true,
            (Some(loaded), Some(own)) => loaded == own,
            (Some(_), None) => false,
        };
        if loaded_from_own_profile {
            crate::audio_config::AudioOverrides {
                volume: self.audio_cli_volume.map(|v| f32::from(v) / 100.0),
                muted: self.audio_cli_muted,
                latency_preset: self.audio_cli_latency_preset,
                ..crate::audio_config::AudioOverrides::default()
            }
        } else {
            crate::audio_config::AudioOverrides {
                volume: self.audio.volume(),
                music_volume: self.audio.music_volume(),
                sfx_volume: self.audio.sfx_volume(),
                muted: self.audio.muted,
                mute_on_unfocus: self.audio.mute_on_unfocus,
                limiter: self.audio.limiter,
                audio_pack: self.audio.audio_pack,
                latency_preset: self.audio.latency_preset,
            }
        }
    }

    /// Declarative `[game.<sha256>.settings]` table for `rom_sha256`, if any.
    pub fn game_settings(&self, rom_sha256: &str) -> Option<&BTreeMap<String, toml::Value>> {
        self.games
            .get(rom_sha256)
            .map(|g| &g.settings)
            .filter(|s| !s.is_empty())
    }

    pub fn config_location(&self) -> ConfigLocation {
        ConfigLocation(match &self.config_source_path {
            Some(path) => vec![path.clone()],
            None => config_search_paths_with_profile(
                self.profile_dir.as_deref(),
                self.shard_root.as_deref(),
            ),
        })
    }

    /// Whether an attended cold launch should start on Dynamic immediately and
    /// compile beside play rather than waiting on the build screen.
    ///
    /// Precedence: explicit `--no-native` (disables native & beside-builds) >
    /// `--no-build-first` (play now) > `--build-first` (wait) >
    /// `[native] play-while-building` in `fn64.toml` > default (`false`).
    /// Note: checks `explicit_no_native` rather than runtime `no_native` so a
    /// cold launch that falls back to Dynamic in `main.rs::enter_native_build`
    /// still compiles beside play.
    pub fn effective_play_while_building(&self) -> bool {
        if self.explicit_no_native {
            return false;
        }
        if self.no_build_first {
            return true;
        }
        if self.force_build_first {
            return false;
        }
        self.native.play_while_building
    }

    /// Whether this launch may start with defaults meant for a player: a game
    /// picked in the app, offline, whose input is not recorded or scripted and
    /// whose picture is not dumped for a comparison.
    pub fn is_players_own_game(&self) -> bool {
        self.players_game && !self.is_scripted()
    }

    /// Whether choosing "Quit to Library" during this session should reopen
    /// the Home/Library window rather than simply exiting.
    pub fn can_return_to_home(&self) -> bool {
        !self.standalone && !self.is_scripted() && self.room_link.is_none() && !self.demo
    }

    pub fn quick_launch_allowed(&self) -> bool {
        self.quick_launch
            .unwrap_or(self.home_action == HomeAction::QuickLaunch)
            && self.home_action != HomeAction::ManageSaves
            && self.is_players_own_game()
            && self.is_attended()
    }

    /// Online, or with input that is recorded or scripted, or with a picture
    /// that is dumped for a comparison.
    fn is_scripted(&self) -> bool {
        self.netplay.is_some()
            || self.field_replay.is_some()
            || self.controller_replay.is_some()
            || self.play_script.is_some()
            || self.debug.record_flight.is_some()
            || self.debug.replay_flight.is_some()
            || self.diagnostics.input_probe.is_some()
            || self.diagnostics.linked_capture_requested()
            || self.diagnostics.frame_dump.is_some()
            || self.diagnostics.sinks.av_sync_frame_dump.is_some()
    }

    /// Whether somebody sits in front of this launch of `--rom` and only wants
    /// to play. A launch that measures, traces, exports or replays keeps the
    /// engine it finds and never waits for a click.
    pub fn is_attended(&self) -> bool {
        self.rom.is_some()
            && !self.is_scripted()
            && !self.demo
            && self.room_link.is_none()
            && self.debug.export_video.is_none()
            && self.diagnostics.perf_probe.is_none()
            && self.diagnostics.perf_report.is_none()
            && self.diagnostics.sinks == SinkKnobs::default()
    }

    /// Whether this launch is an interactive desktop player session (attended
    /// solo play or an online room match) rather than a headless, scripted,
    /// capture, or diagnostic run.
    pub fn is_interactive_desktop_play(&self) -> bool {
        let non_measurement = self.rom.is_some()
            && !self.demo
            && self.field_replay.is_none()
            && self.controller_replay.is_none()
            && self.play_script.is_none()
            && self.debug.record_flight.is_none()
            && self.debug.replay_flight.is_none()
            && self.debug.export_video.is_none()
            && self.diagnostics.input_probe.is_none()
            && !self.diagnostics.linked_capture_requested()
            && self.diagnostics.frame_dump.is_none()
            && self.diagnostics.perf_probe.is_none()
            && self.diagnostics.perf_report.is_none()
            && self.diagnostics.sinks == SinkKnobs::default();
        non_measurement && (self.room_link.is_some() || self.netplay.is_none())
    }

    /// Resolve the profile directories (`config/`, `saves/`, `roms/`) honoring
    /// `--profile-dir` isolation when set.
    pub fn profile_paths(&self) -> crate::profile_paths::ProfilePaths {
        self.player_paths.clone().unwrap_or_else(|| {
            crate::profile_paths::ProfilePaths::resolve(self.profile_dir.as_deref())
        })
    }

    /// The `fn64.toml` a changed setting is saved to: the one this run read,
    /// or the profile's.
    pub fn config_file(&self) -> Option<PathBuf> {
        self.config_source_path
            .clone()
            .or_else(|| self.profile_paths().fn64_toml_path())
    }

    /// Resolve from the real process: parse `argv`, optionally run one-time
    /// legacy config import when no `fn64.toml` exists yet (never on read-only
    /// commands like `--print-config`), read `fn64.toml`, and use the real
    /// environment as the compatibility layer.
    ///
    /// This is `main`'s entry point and the ONLY path that touches global
    /// state. Everything downstream takes the `Knobs` it returns.
    pub fn from_process() -> Self {
        let argv = play_args(normalize_deep_link_argv(std::env::args_os()));
        let json = argv.iter().any(|arg| arg == "--json");
        let mut cli = Cli::try_parse_from(argv).unwrap_or_else(|error| {
            if json && error.use_stderr() {
                println!("{}", serde_json::json!({"error": error.to_string()}));
                std::process::exit(2);
            }
            error.exit()
        });
        if let Some(command) = cli.command.take() {
            tools::run(command, cli.profile_dir.as_deref(), cli.json);
        }
        // Build metadata is purely compile-time / binary-embedded and must
        // never depend on or fail because of user profile state or `fn64.toml`.
        if cli.print_build_info {
            return Self {
                print_build_info: true,
                ..Self::default()
            };
        }
        let export = cli.export_config.take();
        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        if crate::native_program::installed().is_some() && !cli.trial_start && cli.config.is_none()
        {
            cli.config = std::env::current_exe()
                .ok()
                .filter(|exe| exe.with_file_name("game.json").is_file())
                .map(|exe| exe.with_file_name("fn64.toml"))
                .filter(|path| path.is_file());
        }
        #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
        if cli.record_flight.is_some() {
            // Never import, discover or even open a profile before isolation.
            if cli.config.is_some() || export.is_some() {
                eprintln!("Recording requires the built-in settings. Remove --config.");
                std::process::exit(2);
            }
            return Self::resolve(cli, None, |_| None);
        }
        #[cfg(windows)]
        let cli = {
            let mut cli = cli;
            cli.profile_dir = cli.profile_dir.map(|dir| {
                use clap::CommandFactory;
                std::path::absolute(dir).unwrap_or_else(|error| {
                    Cli::command()
                        .error(
                            clap::error::ErrorKind::ValueValidation,
                            format!("cannot resolve --profile-dir: {error}"),
                        )
                        .exit()
                })
            });
            cli
        };
        let mut cli = cli;
        let primary = crate::profile_paths::ProfilePaths::resolve(cli.profile_dir.as_deref());
        let returning_to_home = cli.return_to_home || cli.home_notice.is_some();
        let player_paths = match cli.player_id.as_deref() {
            Some(id) => match crate::user_profiles::UserProfileStore::load(&primary)
                .and_then(|store| store.profile_paths(id))
            {
                Ok(paths) => Some(paths),
                Err(error) if returning_to_home => {
                    eprintln!(
                        "[fn64-shell] cannot restore player {id:?} on return to Home ({error}); using active profile"
                    );
                    cli.player_id = None;
                    None
                }
                Err(error) => {
                    eprintln!("[fn64-shell] cannot open player: {error}");
                    std::process::exit(2);
                }
            },
            None => None,
        };
        if let Some(paths) = &player_paths {
            cli.profile_dir = paths
                .is_isolated()
                .then(|| paths.saves_dir().parent().unwrap().to_owned());
        }
        let profile_paths = player_paths.as_ref().unwrap_or(&primary);
        let is_print_only = export.is_some()
            || cli.print_config
            || cli.print_build_info
            || cli.export_app_identity.is_some();
        if !is_print_only {
            #[cfg(windows)]
            crate::windows_startup::install_log(profile_paths);
            #[cfg(not(windows))]
            {
                crate::runtime_log::init(profile_paths);
                crate::runtime_log::install_panic_hook();
            }
        }
        // The shard root the config search uses must come from the flag or the
        // env directly: it is what tells us WHERE to look, so it cannot itself
        // wait on the file we have not read yet.
        let shard_root_hint = cli
            .shard_root
            .clone()
            .or_else(|| process_env("FN64_SHARD_ROOT").map(PathBuf::from));
        let is_read_only = export.is_some()
            || cli.print_config
            || cli.print_build_info
            || cli.demo
            || cli.export_app_identity.is_some()
            || cli.config.is_some();
        if !is_read_only {
            let search_paths = config_search_paths_with_profile(
                cli.profile_dir.as_deref(),
                shard_root_hint.as_deref(),
            );
            if let Some(config_dir) = profile_paths.config_dir() {
                if let Err(error) = import_legacy_configs_once_checked(config_dir, &search_paths) {
                    eprintln!(
                        "[fn64-shell] ERROR: legacy config import in {} failed ({error})",
                        config_dir.display()
                    );
                }
            }
        }
        let (file, source_path) = try_load_file_config_with_profile_and_path(
            cli.config.as_deref(),
            cli.profile_dir.as_deref(),
            shard_root_hint.as_deref(),
        )
        .unwrap_or_else(|error| {
            eprintln!("{error}");
            std::process::exit(2);
        });
        if let Some(path) = &source_path {
            if cli.print_config || cli.print_build_info {
                eprintln!("[fn64-shell] config loaded from {}", path.display());
            } else {
                println!("[fn64-shell] config loaded from {}", path.display());
            }
        }
        let mut knobs = Knobs::try_resolve_with_os_env(cli, file, process_env, process_env_os)
            .unwrap_or_else(|error| {
                eprintln!("[fn64-shell] {error}");
                std::process::exit(2);
            });
        knobs.player_paths = player_paths;
        knobs.config_source_path = source_path;
        if let Some(url) = &knobs.box_art_index_url {
            if let Err(error) = art_url(url) {
                eprintln!("fn64: invalid box-art-index-url: {error}");
                std::process::exit(2);
            }
        }
        if let Some(path) = export {
            let result = preferences::export(&knobs)
                .and_then(|text| std::fs::write(&path, text).map_err(|e| e.to_string()));
            if let Err(error) = result {
                eprintln!("fn64: cannot export {}: {error}", path.display());
                std::process::exit(1);
            }
            std::process::exit(0);
        }
        knobs
    }

    /// True when an offline mod-isolation surface (`--mod-profile`, `--patch`,
    /// or `--memory-rules`) is active, excluding online play.
    #[cfg(test)]
    pub fn is_offline_mod_isolated(&self) -> bool {
        self.mod_profile.is_some() || self.patch.is_some() || self.memory_rules.is_some()
    }

    /// True when the launch must bypass cached/automatic native AOT builds
    /// (standalone `--memory-rules` runs on the dynamic runtime lane).
    pub fn bypasses_native_aot(&self) -> bool {
        self.memory_rules.is_some()
    }

    /// Reject alternate launch modes that resolved together from any mix of
    /// flag, `fn64.toml` and environment.
    pub fn check_launch_mode(&self) -> Result<(), LaunchConflict> {
        let capture = (
            self.diagnostics.linked_capture_requested(),
            #[cfg(any(fn64_game_linked, test))]
            "--frame-capture-dir",
            #[cfg(not(any(fn64_game_linked, test)))]
            "linked field capture",
        );
        if self.approved_mod_receipt.is_some() {
            if self.mod_profile.is_none() {
                return Err(LaunchConflict::ApprovedModReceiptWithoutProfile);
            }
            if let Some(ref raw) = self.approved_mod_receipt {
                if !fn64_boot_harness::is_valid_sha256_hex(raw) {
                    return Err(LaunchConflict::InvalidApprovedModReceipt);
                }
            }
        }
        if self.play_script.is_some() {
            if self.rom.is_none() && cfg!(not(fn64_game_linked)) {
                return Err(LaunchConflict::PlayScriptWithoutRom);
            }
            for (enabled, flag) in [
                (self.controller_replay.is_some(), "--controller-replay"),
                (self.field_replay.is_some(), "--field-replay"),
                (self.netplay.is_some(), "--netplay-*"),
                (self.room_link.is_some(), "--room-link"),
                (self.patch.is_some(), "--patch"),
                (self.mod_profile.is_some(), "--mod-profile"),
                (self.memory_rules.is_some(), "--memory-rules"),
                (self.debug.record_flight.is_some(), "--record-flight"),
                (self.debug.replay_flight.is_some(), "--replay-flight"),
                (self.debug.export_video.is_some(), "--export-video"),
                (self.demo, "--demo"),
                (self.settings, "--settings"),
                (self.diagnostics.input_probe.is_some(), "--input-probe"),
                capture,
                (self.export_app_identity.is_some(), "--export-app-identity"),
            ] {
                if enabled {
                    return Err(LaunchConflict::PlayScriptWith(flag));
                }
            }
        }
        if self.mod_profile.is_some() {
            if self.rom.is_none() {
                return Err(LaunchConflict::ModProfileWithoutRom);
            }
            for (enabled, flag) in [
                (self.debug.watch_textures, "--watch-textures"),
                (self.patch.is_some(), "--patch"),
                (self.memory_rules.is_some(), "--memory-rules"),
                (self.netplay.is_some(), "--netplay-*"),
                (self.room_link.is_some(), "--room-link"),
                (self.boot_context.is_some(), "--boot-context"),
                (self.controller_replay.is_some(), "--controller-replay"),
                (self.field_replay.is_some(), "--field-replay"),
                (self.debug.record_flight.is_some(), "--record-flight"),
                (self.debug.replay_flight.is_some(), "--replay-flight"),
                (self.debug.export_video.is_some(), "--export-video"),
                (self.demo, "--demo"),
                (self.diagnostics.input_probe.is_some(), "--input-probe"),
                capture,
                (self.export_app_identity.is_some(), "--export-app-identity"),
            ] {
                if enabled {
                    return Err(LaunchConflict::ModProfileWith(flag));
                }
            }
        }
        if self.field_replay.is_some() {
            for (enabled, flag) in [
                (self.controller_replay.is_some(), "--controller-replay"),
                (self.netplay.is_some(), "--netplay-*"),
                (self.patch.is_some(), "--patch"),
                (self.debug.record_flight.is_some(), "--record-flight"),
                (self.debug.replay_flight.is_some(), "--replay-flight"),
                (self.demo, "--demo"),
                (self.settings, "--settings"),
                (self.diagnostics.input_probe.is_some(), "--input-probe"),
                capture,
            ] {
                if enabled {
                    return Err(LaunchConflict::FieldReplayWith(flag));
                }
            }
        }
        if self.netplay.is_some() {
            for (enabled, flag) in [
                (self.patch.is_some(), "--patch"),
                (self.memory_rules.is_some(), "--memory-rules"),
                (self.controller_replay.is_some(), "--controller-replay"),
                (self.debug.ui, "--debug-ui"),
                (self.debug.isviewer, "--isviewer"),
                (self.debug.rt64_dump_dir.is_some(), "--dump-textures"),
                (self.debug.watch_textures, "--watch-textures"),
                (self.debug.record_flight.is_some(), "--record-flight"),
                (self.debug.replay_flight.is_some(), "--replay-flight"),
                (self.debug.export_video.is_some(), "--export-video"),
                (self.demo, "--demo"),
                (self.settings, "--settings"),
                (self.diagnostics.input_probe.is_some(), "--input-probe"),
                capture,
                (self.export_app_identity.is_some(), "--export-app-identity"),
            ] {
                if enabled {
                    return Err(LaunchConflict::NetplayWith(flag));
                }
            }
        }
        if self.memory_rules.is_some() {
            for (enabled, flag) in [
                (self.room_link.is_some(), "--room-link"),
                (self.demo, "--demo"),
                (self.diagnostics.input_probe.is_some(), "--input-probe"),
                (self.export_app_identity.is_some(), "--export-app-identity"),
                (self.field_replay.is_some(), "--field-replay"),
                capture,
            ] {
                if enabled {
                    return Err(LaunchConflict::MemoryRulesWith(flag));
                }
            }
        }
        if self.debug.record_flight.is_some() && self.debug.replay_flight.is_some() {
            return Err(LaunchConflict::RecordAndReplayFlight);
        }
        if self.debug.export_video.is_none() {
            if self.debug.export_video_max_fields.is_some() {
                return Err(LaunchConflict::ExportVideoOptionWithoutExportVideo(
                    "--export-video-max-fields",
                ));
            }
            if self.debug.ffmpeg_bin.is_some() {
                return Err(LaunchConflict::ExportVideoOptionWithoutExportVideo(
                    "--ffmpeg-bin",
                ));
            }
        }
        if self.debug.export_video.is_some() {
            if self.debug.replay_flight.is_none() {
                return Err(LaunchConflict::ExportVideoWithoutReplayFlight);
            }
            for (enabled, flag) in [
                (self.patch.is_some(), "--patch"),
                (self.debug.record_flight.is_some(), "--record-flight"),
                (self.controller_replay.is_some(), "--controller-replay"),
                (self.demo, "--demo"),
                (self.settings, "--settings"),
                (self.diagnostics.input_probe.is_some(), "--input-probe"),
                capture,
                (self.export_app_identity.is_some(), "--export-app-identity"),
            ] {
                if enabled {
                    return Err(LaunchConflict::ExportVideoWith(flag));
                }
            }
        }
        if self.patch.is_some() {
            if self.rom.is_none() {
                return Err(LaunchConflict::PatchWithoutRom);
            }
            for (enabled, flag) in [
                (self.controller_replay.is_some(), "--controller-replay"),
                (self.debug.record_flight.is_some(), "--record-flight"),
                (self.debug.replay_flight.is_some(), "--replay-flight"),
                (self.debug.export_video.is_some(), "--export-video"),
                (self.demo, "--demo"),
                (self.diagnostics.input_probe.is_some(), "--input-probe"),
                capture,
                (self.export_app_identity.is_some(), "--export-app-identity"),
            ] {
                if enabled {
                    return Err(LaunchConflict::PatchWith(flag));
                }
            }
        }
        if !capture.0 {
            return Ok(());
        }
        if self.demo {
            return Err(LaunchConflict::CaptureWithDemo);
        }
        if self.diagnostics.input_probe.is_some() {
            return Err(LaunchConflict::CaptureWithInputProbe);
        }
        Ok(())
    }

    /// The resolved configuration as a `fn64.toml` a user can save verbatim.
    ///
    /// Hand-rendered rather than `toml::to_string`-serialized so the output
    /// carries the section comments that make it a usable starting file, and
    /// so every setting appears even when it is at its default -- a dump whose
    /// defaults are invisible does not answer "what is this run doing?", which
    /// is the whole reason `--print-config` exists.
    pub fn to_toml(&self) -> String {
        fn path_line(key: &str, value: &Option<PathBuf>) -> String {
            match value {
                Some(path) => format!("{key} = {:?}\n", path.display().to_string()),
                None => format!("# {key} = \"...\"   (unset)\n"),
            }
        }

        let mut out = String::new();
        out.push_str("# fn64 configuration. Save as `fn64.toml` next to the shard root, or at\n");
        out.push_str("# `$XDG_CONFIG_HOME/fn64/fn64.toml`. A command-line flag still wins.\n\n");
        if self.fullscreen {
            out.push_str("fullscreen = true\n");
        }
        if let Some(on) = self.quick_launch {
            out.push_str(&format!("quick-launch = {on}\n"));
        }
        if let Some(on) = self.auto_fetch_box_art {
            out.push_str(&format!("auto-fetch-box-art = {on}\n"));
        }
        if let Some(url) = &self.box_art_index_url {
            out.push_str(&format!("box-art-index-url = {:?}\n", url));
        }
        if self.hd_texture_pack.is_some() {
            out.push_str(&path_line("hd-texture-pack", &self.hd_texture_pack));
        }
        out.push_str(&path_line("rom", &self.rom));
        out.push_str(&path_line("patch", &self.patch));
        out.push_str(&path_line("shard-root", &self.shard_root));
        out.push_str(&path_line("boot-context", &self.boot_context));
        if let Some(path) = &self.memory_rules {
            out.push_str(&format!(
                "memory-rules = {:?}\n",
                path.display().to_string()
            ));
        }
        if let Some(path) = &self.mod_profile {
            out.push_str(&format!(
                "mod-profile = {:?}\n",
                path.display().to_string()
            ));
        }
        out.push_str(&format!("recomp = {:?}\n", self.recomp.as_str()));
        out.push_str(&format!("render = {:?}\n", self.render.backend.as_str()));

        out.push_str("\n[audio]\n");
        out.push_str(&format!("enabled = {}\n", self.audio.enabled));
        out.push_str(&format!("priority = {}\n", self.audio.priority));
        match self.audio.priority_join_budget_ms {
            Some(ms) => out.push_str(&format!("priority-join-budget-ms = {ms}\n")),
            None => {
                out.push_str("# priority-join-budget-ms = 0   (ignored: no host join budget)\n")
            }
        }
        if let Some(milli) = self.audio.volume_milli {
            out.push_str(&format!("volume = {:.3}\n", f64::from(milli) / 1000.0));
        }
        if let Some(milli) = self.audio.music_volume_milli {
            out.push_str(&format!("music-volume = {:.3}\n", f64::from(milli) / 1000.0));
        }
        if let Some(milli) = self.audio.sfx_volume_milli {
            out.push_str(&format!("sfx-volume = {:.3}\n", f64::from(milli) / 1000.0));
        }
        if let Some(muted) = self.audio.muted {
            out.push_str(&format!("muted = {muted}\n"));
        }
        if let Some(mute_unfocused) = self.audio.mute_on_unfocus {
            out.push_str(&format!("mute-on-unfocus = {mute_unfocused}\n"));
        }
        if let Some(limiter) = self.audio.limiter {
            out.push_str(&format!("limiter = {limiter}\n"));
        }
        if let Some(audio_pack) = self.audio.audio_pack {
            out.push_str(&format!("audio-pack = {audio_pack}\n"));
        }
        if let Some(preset) = self.audio.latency_preset {
            let preset = toml::Value::try_from(preset).expect("serialize latency-preset");
            out.push_str(&format!("latency-preset = {preset}\n"));
        }

        out.push_str("\n[video]\n");
        match self.video.hud {
            Some(hud) => out.push_str(&format!("hud = {hud}\n")),
            None => out.push_str("# hud = false   (unset: use the saved HUD preference)\n"),
        }
        match self.video.instant_replay {
            Some(enabled) => out.push_str(&format!("instant-replay = {enabled}\n")),
            None => out.push_str("# instant-replay = false   (unset: use the saved preference)\n"),
        }
        if let Some(input_overlay) = self.video.input_overlay {
            out.push_str(&format!("input-overlay = {input_overlay}\n"));
        }
        if let Some(mode) = self.video.solo_screen_crop {
            out.push_str(&format!("solo-screen-crop = {:?}\n", mode.key()));
        }
        if let Some(px) = self.video.crop_inset_px {
            out.push_str(&format!("crop-inset-px = {px}\n"));
        }
        match self.video.overscan {
            Some(px) => out.push_str(&format!("overscan = {px}\n")),
            None => out.push_str("# overscan = 0   (unset: the persisted video config wins)\n"),
        }
        match self.video.camera {
            Some(camera) => {
                let camera = toml::Value::try_from(camera).expect("serialize camera mode");
                out.push_str(&format!("camera = {camera}\n"));
            }
            None => out.push_str("# camera = \"original\"   (unset: use the saved camera)\n"),
        }
        if let Some(scale) = self.video.render_scale {
            let scale = toml::Value::try_from(scale).expect("serialize render-scale");
            out.push_str(&format!("render-scale = {scale}\n"));
        }
        if let Some(style) = self.video.upscale_style {
            let style = toml::Value::try_from(style).expect("serialize upscale style");
            out.push_str(&format!("upscale-style = {style}\n"));
        }
        if let Some(filter) = self.video.sprite_filter {
            let filter = toml::Value::try_from(filter).expect("serialize sprite filter");
            out.push_str(&format!("sprite-filter = {filter}\n"));
        }
        if let Some(af) = self.video.anisotropic_filtering {
            let af = toml::Value::try_from(af).expect("serialize anisotropic-filtering");
            out.push_str(&format!("anisotropic-filtering = {af}\n"));
        }
        if let Some(tf) = self.video.texture_filter {
            let tf = toml::Value::try_from(tf).expect("serialize texture-filter");
            out.push_str(&format!("texture-filter = {tf}\n"));
        }
        if let Some(c32) = self.video.color_32bit {
            let c32 = toml::Value::try_from(c32).expect("serialize color-32bit");
            out.push_str(&format!("color-32bit = {c32}\n"));
        }
        if let Some(gp) = self.video.geometry_precision {
            let gp = toml::Value::try_from(gp).expect("serialize geometry-precision");
            out.push_str(&format!("geometry-precision = {gp}\n"));
        }
        if let Some(msaa) = self.video.msaa {
            let msaa = toml::Value::try_from(msaa).expect("serialize msaa");
            out.push_str(&format!("msaa = {msaa}\n"));
        }
        if let Some(mode) = self.video.anti_aliasing {
            let mode = toml::Value::try_from(mode).expect("serialize anti-aliasing");
            out.push_str(&format!("anti-aliasing = {mode}\n"));
        }
        if let Some(vi_deblur) = self.video.vi_deblur {
            out.push_str(&format!("vi-deblur = {vi_deblur}\n"));
        }
        if let Some(crt) = self.video.crt {
            let crt = toml::Value::try_from(crt).expect("serialize crt");
            out.push_str(&format!("crt = {crt}\n"));
        }
        if let Some(integer_scale) = self.video.integer_scale {
            out.push_str(&format!("integer-scale = {integer_scale}\n"));
        }
        if let Some(hdr) = self.video.hdr {
            let hdr = toml::Value::try_from(hdr).expect("serialize hdr");
            out.push_str(&format!("hdr = {hdr}\n"));
        }
        if let Some(remaster_lighting) = self.video.remaster_lighting {
            let remaster_lighting =
                toml::Value::try_from(remaster_lighting).expect("serialize remaster-lighting");
            out.push_str(&format!("remaster-lighting = {remaster_lighting}\n"));
        }
        if let Some(frame_rate) = self.video.frame_rate {
            let frame_rate = toml::Value::try_from(frame_rate).expect("serialize frame-rate");
            out.push_str(&format!("frame-rate = {frame_rate}\n"));
        }
        if let Some(motion) = self.video.motion_interpolation {
            let motion =
                toml::Value::try_from(motion).expect("serialize motion-interpolation");
            out.push_str(&format!("motion-interpolation = {motion}\n"));
        }
        if let Some(ws) = self.video.widescreen_mode {
            let ws = toml::Value::try_from(ws).expect("serialize widescreen-mode");
            out.push_str(&format!("widescreen-mode = {ws}\n"));
        }
        if let Some(present_mode) = self.video.present_mode {
            let present_mode =
                toml::Value::try_from(present_mode).expect("serialize present-mode");
            out.push_str(&format!("present-mode = {present_mode}\n"));
        }
        if let Some(ui_scale) = self.video.ui_scale {
            let ui_scale = toml::Value::try_from(ui_scale).expect("serialize ui-scale");
            out.push_str(&format!("ui-scale = {ui_scale}\n"));
        }
        out.push_str(&path_line("screenshot-dir", &self.video.screenshot_dir));

        out.push_str("\n[boot]\n");
        out.push_str(&format!(
            "cart-handle-vram = \"0x{:08x}\"\n",
            self.boot.cart_handle_vram
        ));
        out.push_str(&format!(
            "resident-sections = {}\n",
            self.boot.resident_sections
        ));

        out.push_str("\n[debug]\n");
        out.push_str(&format!("ui = {}\n", self.debug.ui));
        if self.debug.dump_textures && self.debug.rt64_dump_dir.is_none() {
            out.push_str("dump-textures = true\n");
        }
        if !self.debug.hd_textures {
            out.push_str("hd-textures = false\n");
        }
        out.push_str(&path_line("record-flight", &self.debug.record_flight));
        out.push_str(&path_line("replay-flight", &self.debug.replay_flight));
        if self.debug.export_video.is_some() {
            out.push_str(&path_line("export-video", &self.debug.export_video));
        }
        if let Some(max_fields) = self.debug.export_video_max_fields {
            out.push_str(&format!("export-video-max-fields = {max_fields}\n"));
        }
        if self.debug.ffmpeg_bin.is_some() {
            out.push_str(&path_line("ffmpeg-bin", &self.debug.ffmpeg_bin));
        }

        out.push_str("\n[netplay]\n");
        let relay_url = toml::Value::String(self.netplay_relay_url.clone());
        out.push_str(&format!("relay-url = {relay_url}\n"));
        if let Some(netplay) = self.netplay {
            out.push_str(&netplay.to_toml());
        }

        out.push_str("\n[native]\n");
        out.push_str(&format!("automatic = {}\n", self.native.automatic));
        let beside_game =
            toml::Value::try_from(self.native.beside_game).expect("serialize beside-game");
        out.push_str(&format!("beside-game = {beside_game}\n"));
        out.push_str(&format!(
            "play-while-building = {}\n",
            self.native.play_while_building
        ));
        out.push_str(&format!(
            "concurrency = {:?}\n",
            self.native.concurrency.toml_token()
        ));

        out.push_str("\n[diagnostics]\n");
        match &self.diagnostics.present_cache {
            Some(mode) => out.push_str(&format!("present-cache = {mode:?}\n")),
            None => out.push_str("# present-cache = \"...\"   (unset)\n"),
        }
        out.push_str(&path_line("frame-dump", &self.diagnostics.frame_dump));
        match self.diagnostics.demo_frames {
            Some(n) => out.push_str(&format!("demo-frames = {n}\n")),
            None => out.push_str("# demo-frames = 0   (unset: run until closed)\n"),
        }
        out.push_str(&format!(
            "demo-zoom-fill = {}\n",
            self.diagnostics.demo_zoom_fill
        ));
        match &self.diagnostics.input_probe {
            Some(key) => out.push_str(&format!("input-probe = {key:?}\n")),
            None => out.push_str("# input-probe = \"Enter\"   (unset)\n"),
        }
        #[cfg(any(fn64_game_linked, test))]
        out.push_str(&path_line(
            "frame-capture-dir",
            &self.diagnostics.linked_capture_dir,
        ));
        for (sha, game) in &self.games {
            out.push_str(&format!("\n[game.{sha:?}]\n"));
            if let Some(camera) = game.camera {
                let v = toml::Value::try_from(camera).expect("serialize game camera");
                out.push_str(&format!("camera = {v}\n"));
            }
            if let Some(scale) = game.render_scale {
                let scale = toml::Value::try_from(scale).expect("serialize game render-scale");
                out.push_str(&format!("render-scale = {scale}\n"));
            }
            if let Some(style) = game.upscale_style {
                let v = toml::Value::try_from(style).expect("serialize game upscale-style");
                out.push_str(&format!("upscale-style = {v}\n"));
            }
            if let Some(filter) = game.sprite_filter {
                let v = toml::Value::try_from(filter).expect("serialize game sprite-filter");
                out.push_str(&format!("sprite-filter = {v}\n"));
            }
            if let Some(af) = game.anisotropic_filtering {
                let v = toml::Value::try_from(af).expect("serialize game anisotropic-filtering");
                out.push_str(&format!("anisotropic-filtering = {v}\n"));
            }
            if let Some(tf) = game.texture_filter {
                let v = toml::Value::try_from(tf).expect("serialize game texture-filter");
                out.push_str(&format!("texture-filter = {v}\n"));
            }
            if let Some(c32) = game.color_32bit {
                let v = toml::Value::try_from(c32).expect("serialize game color-32bit");
                out.push_str(&format!("color-32bit = {v}\n"));
            }
            if let Some(gp) = game.geometry_precision {
                let v = toml::Value::try_from(gp).expect("serialize game geometry-precision");
                out.push_str(&format!("geometry-precision = {v}\n"));
            }
            if let Some(msaa) = game.msaa {
                let v = toml::Value::try_from(msaa).expect("serialize game msaa");
                out.push_str(&format!("msaa = {v}\n"));
            }
            if let Some(aa) = game.anti_aliasing {
                let v = toml::Value::try_from(aa).expect("serialize game anti-aliasing");
                out.push_str(&format!("anti-aliasing = {v}\n"));
            }
            if let Some(vi_deblur) = game.vi_deblur {
                out.push_str(&format!("vi-deblur = {vi_deblur}\n"));
            }
            if let Some(crt) = game.crt {
                let v = toml::Value::try_from(crt).expect("serialize game crt");
                out.push_str(&format!("crt = {v}\n"));
            }
            if let Some(integer_scale) = game.integer_scale {
                out.push_str(&format!("integer-scale = {integer_scale}\n"));
            }
            if let Some(hdr) = game.hdr {
                let v = toml::Value::try_from(hdr).expect("serialize game hdr");
                out.push_str(&format!("hdr = {v}\n"));
            }
            if let Some(remaster_lighting) = game.remaster_lighting {
                let v = toml::Value::try_from(remaster_lighting)
                    .expect("serialize game remaster-lighting");
                out.push_str(&format!("remaster-lighting = {v}\n"));
            }
            if let Some(frame_rate) = game.frame_rate {
                let v = toml::Value::try_from(frame_rate).expect("serialize game frame-rate");
                out.push_str(&format!("frame-rate = {v}\n"));
            }
            if let Some(motion) = game.motion_interpolation {
                let v = toml::Value::try_from(motion)
                    .expect("serialize game motion-interpolation");
                out.push_str(&format!("motion-interpolation = {v}\n"));
            }
            if let Some(ws) = game.widescreen_mode {
                let v = toml::Value::try_from(ws).expect("serialize game widescreen-mode");
                out.push_str(&format!("widescreen-mode = {v}\n"));
            }
            if let Some(px) = game.overscan {
                out.push_str(&format!("overscan = {px}\n"));
            }
            if !game.settings.is_empty() {
                out.push_str(&format!("\n[game.{sha:?}.settings]\n"));
                let mut single = toml::Table::new();
                for (k, v) in &game.settings {
                    single.insert(k.clone(), v.clone());
                }
                out.push_str(
                    &toml::to_string(&single).expect("serialize [game.<sha>.settings] table"),
                );
            }
        }
        out
    }
}

/// Where `fn64.toml` is looked for, in order. When `profile_dir` is set
/// (`--profile-dir <DIR>`), the search is strictly isolated to
/// `<DIR>/config/fn64.toml` so host configs never leak into isolated peers.
pub fn config_search_paths_with_profile(
    profile_dir: Option<&Path>,
    shard_root: Option<&Path>,
) -> Vec<PathBuf> {
    if let Some(dir) = profile_dir {
        return vec![dir.join("config").join("fn64.toml")];
    }
    config_search_paths(shard_root)
}

/// Where `fn64.toml` is looked for when no `--profile-dir` is active.
pub fn config_search_paths(shard_root: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(root) = shard_root {
        paths.push(root.join("fn64.toml"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(xdg).join("fn64").join("fn64.toml"));
    }
    // The same platform config directory `input_map.rs` and `video_config.rs`
    // already write into, so all three of fn64's config files live together.
    if let Some(dir) = dirs::config_dir() {
        paths.push(dir.join("fn64").join("fn64.toml"));
    }
    paths
}

/// Read the first `fn64.toml` that exists, or the one `--config` named.
pub fn load_file_config(
    explicit: Option<&Path>,
    shard_root: Option<&Path>,
) -> Option<FileConfig> {
    load_file_config_with_profile(explicit, None, shard_root)
}

/// Read `fn64.toml`, isolating discovery to `profile_dir/config/fn64.toml` when
/// `--profile-dir` is set.
pub fn load_file_config_with_profile(
    explicit: Option<&Path>,
    profile_dir: Option<&Path>,
    shard_root: Option<&Path>,
) -> Option<FileConfig> {
    try_load_file_config_with_profile_and_path(explicit, profile_dir, shard_root)
        .unwrap_or_else(|error| panic!("{error}"))
        .0
}

fn try_load_file_config_with_profile_and_path(
    explicit: Option<&Path>,
    profile_dir: Option<&Path>,
    shard_root: Option<&Path>,
) -> Result<(Option<FileConfig>, Option<PathBuf>), String> {
    if let Some(path) = explicit {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("fn64: --config {} could not be read: {error}", path.display()))?;
        let parsed = parse_file_config(&text)
            .map_err(|error| format!("fn64: --config {} is malformed: {error}", path.display()))?;
        if !parsed.ignored_keys.is_empty() {
            eprintln!("{}", format_ignored_keys_warning(path, &parsed.ignored_keys));
        }
        return Ok((Some(parsed.config), Some(path.to_path_buf())));
    }
    for path in config_search_paths_with_profile(profile_dir, shard_root) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match parse_file_config(&text) {
            Ok(parsed) => {
                if !parsed.ignored_keys.is_empty() {
                    eprintln!(
                        "{}",
                        format_ignored_keys_warning(&path, &parsed.ignored_keys)
                    );
                }
                return Ok((Some(parsed.config), Some(path)));
            }
            Err(error) => {
                eprintln!(
                    "[fn64-shell] WARNING: config {} is malformed ({error}); \
                     falling back to defaults without modifying the file on disk.",
                    path.display()
                );
                return Ok((None, None));
            }
        }
    }
    Ok((None, None))
}

/// Outcome of one-time legacy `video.toml`/`input.toml` import into `fn64.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyConfigImport {
    /// `fn64.toml` already exists; legacy files were not touched.
    AlreadyPresent,
    /// Neither `video.toml` nor `input.toml` existed in `config_dir`.
    NothingToImport,
    /// Imported legacy settings into a newly created `fn64.toml`.
    Imported {
        path: PathBuf,
        video_imported: bool,
        input_imported: bool,
        games_imported: usize,
    },
}

/// One-time migration of legacy `video.toml` and `input.toml` into `fn64.toml`.
///
/// Convenience wrapper that checks only `config_dir/fn64.toml`.
pub fn import_legacy_configs_once(config_dir: &Path) -> std::io::Result<LegacyConfigImport> {
    let target = config_dir.join("fn64.toml");
    import_legacy_configs_once_checked(config_dir, &[target])
}

/// One-time migration of legacy `video.toml` and `input.toml` into
/// `<config_dir>/fn64.toml`, skipping if ANY candidate in `search_paths`
/// already exists so we never create a shadowed duplicate.
///
/// Fails loudly (`InvalidData`) if an existing `video.toml` or `input.toml` is
/// malformed instead of writing a partial `fn64.toml` that would suppress retry.
/// Installs `fn64.toml` via temp + `sync_all` + atomic no-clobber install +
/// directory fsync.
pub fn import_legacy_configs_once_checked(
    config_dir: &Path,
    search_paths: &[PathBuf],
) -> std::io::Result<LegacyConfigImport> {
    let target = config_dir.join("fn64.toml");
    for candidate in search_paths {
        if candidate.try_exists()? {
            return Ok(LegacyConfigImport::AlreadyPresent);
        }
    }
    if target.try_exists()? {
        return Ok(LegacyConfigImport::AlreadyPresent);
    }
    let video_path = config_dir.join("video.toml");
    let input_path = config_dir.join("input.toml");
    let has_video = video_path.is_file();
    let has_input = input_path.is_file();
    if !has_video && !has_input {
        return Ok(LegacyConfigImport::NothingToImport);
    }

    let mut root = toml::Table::new();
    let mut games: BTreeMap<String, FileGameConfig> = BTreeMap::new();
    let mut video_imported = false;
    let mut input_imported = false;

    if has_video {
        let text = std::fs::read_to_string(&video_path)?;
        let legacy = toml::from_str::<crate::video_config::VideoConfig>(&text).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "malformed legacy video config {}: {err}",
                    video_path.display()
                ),
            )
        })?;
        let mut v = toml::Table::new();
        v.insert("hud".into(), toml::Value::Boolean(legacy.hud));
        v.insert(
            "overscan".into(),
            toml::Value::Integer(i64::from(legacy.overscan)),
        );
        v.insert("zoom-fill".into(), toml::Value::Boolean(legacy.zoom_fill));
        v.insert(
            "display-filter".into(),
            toml::Value::try_from(legacy.display_filter).expect("serialize display_filter"),
        );
        v.insert(
            "upscale-style".into(),
            toml::Value::try_from(legacy.upscale_style).expect("serialize upscale_style"),
        );
        v.insert(
            "sprite-filter".into(),
            toml::Value::try_from(legacy.sprite_filter).expect("serialize sprite_filter"),
        );
        v.insert(
            "msaa".into(),
            toml::Value::try_from(legacy.msaa).expect("serialize msaa"),
        );
        v.insert(
            "anti-aliasing".into(),
            toml::Value::try_from(legacy.anti_aliasing).expect("serialize anti_aliasing"),
        );
        v.insert("vi-deblur".into(), toml::Value::Boolean(legacy.vi_deblur));
        v.insert(
            "crt".into(),
            toml::Value::try_from(legacy.crt).expect("serialize crt"),
        );
        v.insert(
            "integer-scale".into(),
            toml::Value::Boolean(legacy.integer_scale),
        );
        v.insert(
            "hdr".into(),
            toml::Value::try_from(legacy.hdr).expect("serialize hdr"),
        );
        v.insert(
            "remaster-lighting".into(),
            toml::Value::try_from(legacy.remaster_lighting).expect("serialize remaster-lighting"),
        );
        v.insert(
            "frame-rate".into(),
            toml::Value::try_from(legacy.frame_rate).expect("serialize frame-rate"),
        );
        v.insert(
            "motion-interpolation".into(),
            toml::Value::try_from(legacy.motion_interpolation)
                .expect("serialize motion-interpolation"),
        );
        v.insert(
            "widescreen-mode".into(),
            toml::Value::try_from(legacy.widescreen_mode).expect("serialize widescreen-mode"),
        );
        v.insert(
            "ui-scale".into(),
            toml::Value::try_from(legacy.ui_scale).expect("serialize ui-scale"),
        );
        root.insert("video".into(), toml::Value::Table(v));
        for (sha, cam) in legacy.game_cameras {
            if fn64_boot_harness::is_valid_sha256_hex(&sha) {
                games.entry(sha).or_default().camera = Some(cam);
            }
        }
        for (sha, res) in legacy.game_resolutions {
            if fn64_boot_harness::is_valid_sha256_hex(&sha) {
                games.entry(sha).or_default().render_scale = Some(res);
            }
        }
        video_imported = true;
    }

    if has_input {
        let text = std::fs::read_to_string(&input_path)?;
        let table = toml::from_str::<toml::Table>(&text).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "malformed legacy input config {}: {err}",
                    input_path.display()
                ),
            )
        })?;
        root.insert("input".into(), toml::Value::Table(table));
        input_imported = true;
    }

    let games_imported = games.len();
    if !games.is_empty() {
        let mut game_table = toml::Table::new();
        for (sha, cfg) in games {
            let value = toml::Value::try_from(cfg).expect("serialize FileGameConfig");
            game_table.insert(sha, value);
        }
        root.insert("game".into(), toml::Value::Table(game_table));
    }

    let rendered = format!(
        "# Imported automatically from legacy video.toml / input.toml.\n{}",
        toml::to_string_pretty(&root).expect("serialize imported fn64.toml")
    );
    // Validate our generated TOML parses cleanly with zero unknown keys before
    // touching disk.
    let imported = parse_file_config(&rendered)
        .expect("legacy config import must emit a valid FileConfig");
    assert!(
        imported.ignored_keys.is_empty(),
        "legacy config import emitted unknown keys: {:?}",
        imported.ignored_keys
    );

    std::fs::create_dir_all(config_dir)?;
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (tmp, mut file) = loop {
        let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let tmp = config_dir.join(format!(
            ".fn64.toml.{}.{serial}.tmp",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let write_res = file
        .write_all(rendered.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if !crate::save_file::install_file_no_clobber(&tmp, &target)? {
        return Ok(LegacyConfigImport::AlreadyPresent);
    }
    crate::save_file::sync_dir(config_dir);
    println!(
        "[fn64-shell] imported legacy config into {} (video={}, input={}, games={})",
        target.display(),
        video_imported,
        input_imported,
        games_imported
    );
    Ok(LegacyConfigImport::Imported {
        path: target,
        video_imported,
        input_imported,
        games_imported,
    })
}

pub(crate) fn build_commit() -> Option<&'static str> {
    option_env!("FN64_BUILD_SHA").filter(|s| valid_revision(s))
}

pub(crate) fn valid_revision(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|c| c.is_ascii_hexdigit())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum BuildFeature {
    RuntimeRom,
    Rt64,
    PlayRecording,
}

pub(crate) fn build_features() -> Vec<BuildFeature> {
    let mut features = Vec::new();
    if cfg!(feature = "runtime-rom") {
        features.push(BuildFeature::RuntimeRom);
    }
    if cfg!(feature = "rt64") {
        features.push(BuildFeature::Rt64);
    }
    if cfg!(all(feature = "play-recording", not(fn64_game_linked))) {
        features.push(BuildFeature::PlayRecording);
    }
    features
}

/// Build metadata emitted by `--print-build-info` as JSON.
pub fn build_info_json() -> String {
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    let engine_revision = crate::aot_manager::engine_revision();
    #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
    let engine_revision: Option<&str> = None;

    let linked_title = crate::title::LINKED_TITLE_MANIFEST
        .as_ref()
        .map(|manifest| manifest.title);

    let features = build_features();
    #[cfg_attr(
        not(all(fn64_runtime_rom, not(fn64_game_linked))),
        allow(unused_mut)
    )]
    let mut payload = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "engine_revision": engine_revision,
        "linked_title": linked_title,
        "features": features,
    });
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    if let Some(rom) = crate::native_program::installed() {
        payload["native_rom"] = serde_json::Value::String(rom);
    }
    serde_json::to_string_pretty(&payload).expect("build info JSON serialization cannot fail")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_positional_argument_survives_relaunch_and_is_replaced_on_switch() {
        let args = ["fn64", "sample.ZIP", "--no-native"].map(std::ffi::OsString::from);
        let cli = Cli::try_parse_from(play_args(args.to_vec())).unwrap();
        assert_eq!(cli.rom, Some(PathBuf::from("sample.ZIP")));
        let next =
            crate::relaunch::build_relaunch_argv(&args, Some(std::path::Path::new("other.zip")));
        assert_eq!(
            Cli::try_parse_from(next).unwrap().rom,
            Some(PathBuf::from("other.zip"))
        );
    }

    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    #[test]
    fn motion_qualification_session_distinguishes_local_marker_from_ssh() {
        let ssh = |value: &str| {
            Knobs::resolve(
                Cli::parse_from(["fn64", "--qualify-motion", "metal"]),
                None,
                |key| (key == "SSH_CONNECTION").then(|| value.to_owned()),
            )
            .qualify_motion
            .unwrap()
            .ssh_session
        };
        assert!(!ssh("127.0.0.1 0 127.0.0.1 0"));
        assert!(!ssh("::1 0 ::1 0"));
        assert!(ssh("127.0.0.1 4123 127.0.0.1 22"));
        assert!(ssh("192.0.2.1 0 127.0.0.1 0"));
        assert!(ssh("127.0.0.1 0 192.0.2.1 0"));
        assert!(ssh("invalid"));
    }

    #[test]
    fn field_replay_requires_a_record_and_exclusive_input() {
        assert!(Cli::try_parse_from(["fn64", "--field-replay", "input"]).is_err());
        assert!(Cli::try_parse_from(["fn64", "--field-record", "output"]).is_err());
        let args = [
            "fn64",
            "--field-replay",
            "input",
            "--field-record",
            "output",
        ];
        let knobs = Knobs::resolve(Cli::parse_from(args), None, |_| None);
        assert!(knobs.check_launch_mode().is_ok());
        let knobs = Knobs::resolve(
            Cli::parse_from(args.into_iter().chain(["--controller-replay", "other"])),
            None,
            |_| None,
        );
        assert_eq!(
            knobs.check_launch_mode(),
            Err(LaunchConflict::FieldReplayWith("--controller-replay"))
        );
    }

    #[test]
    fn replay_is_explicit_and_can_start_after_game_settings() {
        let resolve = |cli| Knobs::resolve(cli, None, |_| None);
        assert!(resolve(Cli::parse_from(["fn64"]))
            .controller_replay
            .is_none());
        let knobs = resolve(Cli::parse_from([
            "fn64",
            "--settings",
            "--controller-replay",
            "match.schedule",
        ]));
        assert_eq!(
            knobs.controller_replay.as_deref(),
            Some(std::path::Path::new("match.schedule"))
        );
        let knobs = Knobs::resolve(
            Cli::parse_from(["fn64", "--controller-replay=match.schedule"]),
            None,
            |key| (key == "FN64_INPUT_PROBE").then(|| "KeyA".to_owned()),
        );
        assert!(knobs.diagnostics.input_probe.is_none());
        for flag in [
            "--demo",
            "--print-config",
            "--export-app-identity=out",
            "--input-probe=KeyA",
        ] {
            assert!(
                Cli::try_parse_from(["fn64", flag, "--controller-replay=match.schedule"]).is_err()
            );
        }
    }

    #[test]
    fn field_capture_dir_resolves_flag_then_file_then_env() {
        let env = |key: &str| (key == "FN64_FRAME_CAPTURE_DIR").then(|| "/env/dir".to_owned());
        let file = || {
            Some(FileConfig {
                diagnostics: FileDiagnostics {
                    frame_capture_dir: Some(PathBuf::from("/file/dir")),
                    ..FileDiagnostics::default()
                },
                ..FileConfig::default()
            })
        };
        let flag = || Cli::parse_from(["fn64", "--frame-capture-dir", "/flag/dir"]);
        let bare = || Cli::parse_from(["fn64"]);
        let dir = |knobs: Knobs| knobs.diagnostics.linked_capture_dir;
        assert_eq!(dir(Knobs::resolve(flag(), file(), env)), Some("/flag/dir".into()));
        assert_eq!(dir(Knobs::resolve(bare(), file(), env)), Some("/file/dir".into()));
        assert_eq!(dir(Knobs::resolve(bare(), None, env)), Some("/env/dir".into()));
        assert_eq!(dir(Knobs::resolve(bare(), None, |_| None)), None);
        assert_eq!(
            dir(Knobs::resolve(bare(), None, |key| {
                (key == "FN64_FRAME_CAPTURE_DIR").then(String::new)
            })),
            None,
            "an empty compatibility variable is unset"
        );
        let file_text = "[diagnostics]\nframe-capture-dir = \"/toml/dir\"\n";
        let parsed: FileConfig = toml::from_str(file_text).expect("fn64.toml key parses");
        assert_eq!(
            dir(Knobs::resolve(bare(), Some(parsed), |_| None)),
            Some("/toml/dir".into())
        );
        assert!(Knobs::resolve(flag(), None, |_| None)
            .to_toml()
            .contains("frame-capture-dir = \"/flag/dir\""));
        // The capture drives the scripted route, so it composes with a replay.
        assert!(Cli::try_parse_from([
            "fn64",
            "--frame-capture-dir=/x",
            "--controller-replay=match.schedule"
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["fn64", "--frame-capture-dir=/x", "--input-probe=KeyA"]).is_err());
    }

    #[test]
    fn launch_mode_conflicts_are_enforced_on_resolved_sources() {
        let capture_file = || {
            Some(FileConfig {
                diagnostics: FileDiagnostics {
                    frame_capture_dir: Some(PathBuf::from("/file/dir")),
                    ..FileDiagnostics::default()
                },
                ..FileConfig::default()
            })
        };
        let capture_env =
            |key: &str| (key == "FN64_FRAME_CAPTURE_DIR").then(|| "/env/dir".to_owned());
        let probe = || Cli::parse_from(["fn64", "--input-probe", "KeyA"]);
        let demo = || Cli::parse_from(["fn64", "--demo"]);
        let bare = || Cli::parse_from(["fn64"]);
        let check = |knobs: Knobs| knobs.check_launch_mode();

        assert_eq!(
            check(Knobs::resolve(probe(), capture_file(), |_| None)),
            Err(LaunchConflict::CaptureWithInputProbe),
            "a fn64.toml capture dir must not silently override --input-probe"
        );
        assert_eq!(
            check(Knobs::resolve(probe(), None, capture_env)),
            Err(LaunchConflict::CaptureWithInputProbe)
        );
        let probe_env = |key: &str| match key {
            "FN64_INPUT_PROBE" => Some("KeyA".to_owned()),
            _ => capture_env(key),
        };
        assert_eq!(
            check(Knobs::resolve(bare(), None, probe_env)),
            Err(LaunchConflict::CaptureWithInputProbe)
        );
        assert_eq!(
            check(Knobs::resolve(demo(), None, capture_env)),
            Err(LaunchConflict::CaptureWithDemo)
        );
        assert_eq!(check(Knobs::resolve(bare(), capture_file(), capture_env)), Ok(()));
        assert_eq!(check(Knobs::resolve(probe(), None, |_| None)), Ok(()));
        assert_eq!(check(Knobs::resolve(demo(), None, |_| None)), Ok(()));
        // A replay drops the input probe, so a capture composes with it.
        let replay = Cli::parse_from(["fn64", "--controller-replay", "match.schedule"]);
        assert_eq!(check(Knobs::resolve(replay, None, probe_env)), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn field_capture_dir_env_keeps_a_non_utf8_path() {
        use std::os::unix::ffi::OsStringExt as _;
        let raw = std::ffi::OsString::from_vec(b"/captures/\xffmatch".to_vec());
        let expected = PathBuf::from(raw.clone());
        let knobs = Knobs::resolve_with_os_env(
            Cli::parse_from(["fn64"]),
            None,
            |_| None,
            |key| (key == "FN64_FRAME_CAPTURE_DIR").then(|| raw.clone()),
        );
        assert_eq!(knobs.diagnostics.linked_capture_dir, Some(expected));
        let empty = Knobs::resolve_with_os_env(
            Cli::parse_from(["fn64"]),
            None,
            |_| None,
            |key| (key == "FN64_FRAME_CAPTURE_DIR").then(std::ffi::OsString::new),
        );
        assert_eq!(empty.diagnostics.linked_capture_dir, None);
    }

    /// The precedence contract in one test: a flag beats an environment
    /// variable, and the same environment variable beats the default.
    ///
    /// Both halves use the SAME env closure, so the only difference between
    /// them is whether the flag was passed -- which is what makes this an
    /// assertion about precedence rather than two unrelated resolutions.
    #[test]
    fn env_var_loses_to_flag_and_wins_over_default() {
        let knobs = Knobs::resolve(
            Cli::parse_from(["fn64", "--render", "reference"]),
            None,
            |name| (name == "FN64_RENDER").then(|| "wgpu".to_string()),
        );
        assert_eq!(knobs.render.backend, RenderBackendKind::Reference);
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, |name| {
            (name == "FN64_RENDER").then(|| "wgpu".to_string())
        });
        assert_eq!(knobs.render.backend, RenderBackendKind::Wgpu);
    }

    /// The middle rung the previous test skips: `fn64.toml` outranks the
    /// environment, and a flag still outranks the file.
    #[test]
    fn file_config_sits_between_the_flag_and_the_environment() {
        let file = || FileConfig {
            render: Some(RenderBackendKind::Rt64),
            ..FileConfig::default()
        };
        let env = |name: &str| (name == "FN64_RENDER").then(|| "wgpu".to_string());

        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file()), env);
        assert_eq!(
            knobs.render.backend,
            RenderBackendKind::Rt64,
            "the file must beat the environment"
        );

        let knobs = Knobs::resolve(
            Cli::parse_from(["fn64", "--render", "reference"]),
            Some(file()),
            env,
        );
        assert_eq!(
            knobs.render.backend,
            RenderBackendKind::Reference,
            "the flag must beat the file"
        );
    }

    #[test]
    fn quick_launch_bypasses_recordings_replays_and_rooms() {
        let allowed = |action: &str, flags: &[&str]| {
            let args = [
                "fn64",
                "--rom",
                "/a.z64",
                "--players-game",
                "--home-action",
                action,
            ];
            Knobs::resolve(Cli::parse_from(args.iter().chain(flags)), None, |_| None)
                .quick_launch_allowed()
        };
        assert!(allowed("quick-launch", &[]));
        assert!(!allowed("manage-saves", &[]));
        assert!(!allowed("cold-boot", &[]));
        for flags in [
            &["--record-flight=/x"][..],
            &["--replay-flight=/x"],
            &["--field-replay=/x", "--field-record=/y"],
            &["--controller-replay=/x"],
            &[
                "--netplay-role=host",
                "--netplay-bind=127.0.0.1:0",
                "--netplay-peer=127.0.0.1:9",
                "--netplay-session=00000000000000000000000000000001",
                "--netplay-delay=3",
                "--netplay-capacity=8",
                "--netplay-host-ports=1",
                "--netplay-guest-ports=2",
                "--netplay-handshake-timeout-ms=1000",
            ],
        ] {
            assert!(!allowed("quick-launch", flags), "{flags:?}");
        }
    }

    #[test]
    fn only_an_offline_unscripted_game_the_player_picked_gets_player_defaults() {
        let own_with = |args: &[&str], file: Option<FileConfig>, variable: &str| {
            let args = ["fn64", "--rom", "/a.z64"].iter().chain(args);
            let env = |name: &str| (name == variable).then(|| "/x".to_owned());
            Knobs::resolve(Cli::parse_from(args), file, env).is_players_own_game()
        };
        let own = |args: &[&str]| own_with(args, None, "");
        assert!(own(&["--players-game"]));
        assert!(!own(&[]), "a script's launch");
        for scripted in [
            &["--controller-replay=/x"][..],
            &["--field-replay=/x", "--field-record=/y"],
            &["--replay-flight=/x"],
            &["--record-flight=/x"],
            &["--input-probe=KeyA"],
            &["--frame-capture-dir=/x"],
            &["--frame-dump=/x"],
        ] {
            let args = [&["--players-game"], scripted].concat();
            assert!(!own(&args), "{scripted:?}");
        }
        for variable in ["FN64_FRAME_DUMP", "FN64_AV_SYNC_FRAME_DUMP"] {
            assert!(!own_with(&["--players-game"], None, variable), "{variable}");
        }
        let file = toml::from_str("[diagnostics]\nframe-dump = \"/x\"").expect("config");
        assert!(!own_with(&["--players-game"], Some(file), ""), "fn64.toml");
        let netplay = [
            "--players-game",
            "--netplay-role=host",
            "--netplay-bind=127.0.0.1:0",
            "--netplay-peer=127.0.0.1:9",
            "--netplay-session=00000000000000000000000000000001",
            "--netplay-delay=3",
            "--netplay-capacity=8",
            "--netplay-host-ports=1",
            "--netplay-guest-ports=2",
            "--netplay-handshake-timeout-ms=1000",
        ];
        assert!(!own(&netplay), "a match");
    }

    /// With nothing set anywhere, every knob is its documented default. This
    /// is what `--print-config` prints on a bare run, and what the shell boots
    /// with when a player has configured nothing at all.
    #[test]
    fn nothing_set_anywhere_resolves_to_the_documented_defaults() {
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, |_| None);
        assert_eq!(knobs, Knobs::default());
        assert_eq!(
            knobs.render.backend == RenderBackendKind::Wgpu,
            crate::stack::RUNTIME_ROM,
            "only the runtime-ROM lane defaults to wgpu"
        );
        assert_eq!(knobs.recomp, COMPILED_RECOMP_LANE);
        assert!(knobs.audio.enabled);
        assert!(knobs.audio.priority);
        assert_eq!(knobs.video.hud, None);
        assert_eq!(knobs.video.camera, None);
        assert_eq!(knobs.boot.cart_handle_vram, DEFAULT_CART_HANDLE_VRAM);
        assert_eq!(knobs.boot.resident_sections, DEFAULT_RESIDENT_SECTIONS);
    }

    /// The compatibility layer has to preserve the EXACT spellings the old
    /// `std::env::var` sites accepted, or a script that worked yesterday
    /// silently changes meaning today. These are the three that were not a
    /// plain parse.
    #[test]
    fn the_env_compat_layer_preserves_the_historic_spellings() {
        // FN64_AUDIO_PRIORITY: anything but "0" is ON (main.rs:676).
        for (value, expected) in [("0", false), ("1", true), ("", true)] {
            let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, |name| {
                (name == "FN64_AUDIO_PRIORITY").then(|| value.to_string())
            });
            // An EMPTY value is filtered out by `env_str` and so falls through
            // to the default, which is also `true` -- the same outcome the old
            // `.map(|value| value != "0")` produced.
            assert_eq!(
                knobs.audio.priority, expected,
                "FN64_AUDIO_PRIORITY={value:?}"
            );
        }

        // FN64_HUD: 1/true/on, and nothing else (stack.rs:144).
        for (value, expected) in [
            ("1", true),
            ("true", true),
            ("on", true),
            ("0", false),
            ("yes", false),
        ] {
            let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, |name| {
                (name == "FN64_HUD").then(|| value.to_string())
            });
            assert_eq!(knobs.video.hud, Some(expected), "FN64_HUD={value:?}");
        }

        // FN64_NO_AUDIO: PRESENCE disables, whatever the value (main.rs:2527).
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, |name| {
            (name == "FN64_NO_AUDIO").then(String::new)
        });
        assert!(!knobs.audio.enabled, "FN64_NO_AUDIO set means no audio");
    }

    /// `--hud` and `--no-audio` are bare flags, so they can only turn their
    /// setting ON. Absent means "defer to the file, then the environment".
    #[test]
    fn bare_flags_turn_a_setting_on_and_absence_defers() {
        let knobs = Knobs::resolve(
            Cli::parse_from(["fn64", "--hud", "--no-audio"]),
            None,
            |_| None,
        );
        assert_eq!(knobs.video.hud, Some(true));
        assert!(!knobs.audio.enabled);

        // Absent, with the file asking for the HUD: the file wins.
        let knobs = Knobs::resolve(
            Cli::parse_from(["fn64"]),
            Some(FileConfig {
                video: FileVideo {
                    hud: Some(true),
                    ..FileVideo::default()
                },
                ..FileConfig::default()
            }),
            |_| None,
        );
        assert_eq!(knobs.video.hud, Some(true));
    }

    #[test]
    fn camera_flag_overrides_video_table_and_both_require_a_known_mode() {
        let resolve = |args: &[&str]| {
            let file = toml::from_str("[video]\ncamera = 'widescreen'").unwrap();
            Knobs::resolve(Cli::parse_from(args), Some(file), |_| None)
                .video
                .camera
        };
        assert_eq!(resolve(&["fn64"]), Some(CameraAspect::Widescreen));
        assert_eq!(
            resolve(&["fn64", "--camera", "original"]),
            Some(CameraAspect::Original)
        );
        assert!(Cli::try_parse_from(["fn64", "--camera", "stretch"]).is_err());
        assert!(toml::from_str::<FileConfig>("[video]\ncamera = 'stretch'").is_err());
    }

    /// The cart handle is hex with an optional `0x`, and it is the one knob
    /// whose default is a specific title's address.
    #[test]
    fn cart_handle_vram_parses_hex_with_or_without_the_prefix() {
        for spelling in ["0x800839A0", "800839a0", " 0x800839a0 "] {
            let knobs = Knobs::resolve(
                Cli::parse_from(["fn64", "--cart-handle-vram", spelling]),
                None,
                |_| None,
            );
            assert_eq!(knobs.boot.cart_handle_vram, 0x8008_39A0, "{spelling:?}");
        }
    }

    /// `--print-config`'s output has to round-trip: a user saves it as
    /// `fn64.toml`, and the next run must resolve to the same thing. If this
    /// breaks, `--print-config` is emitting a file its own parser rejects.
    #[test]
    fn print_config_output_parses_back_to_the_same_knobs() {
        let original = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--render",
                "wgpu",
                // The lane must be the compiled one -- `--recomp` asserts
                // rather than selects (see the two tests below).
                "--recomp",
                COMPILED_RECOMP_LANE.as_str(),
                "--hud",
                "--overscan",
                "8",
                "--camera",
                "widescreen",
                "--render-scale",
                "4x",
                "--upscale-style",
                "native-match",
                "--sprite-filter",
                "edge-smooth",
                "--anti-aliasing",
                "fxaa",
                "--resident-sections",
                "2",
                "--cart-handle-vram",
                "0x800839a0",
                "--audio-priority-join-budget-ms",
                "4",
            ]),
            None,
            |_| None,
        );
        let text = original.to_toml();
        let parsed: FileConfig = toml::from_str(&text).unwrap_or_else(|error| {
            panic!("--print-config emitted unparseable TOML: {error}\n{text}")
        });
        let round_tripped = Knobs::resolve(Cli::parse_from(["fn64"]), Some(parsed), |_| None);
        assert_eq!(round_tripped, original);
    }

    /// clap's own derive contract: every flag has a doc comment, so `--help`
    /// is the discoverability surface this task exists to create. A missing
    /// `about` would silently produce a blank help line.
    #[test]
    fn help_names_every_user_facing_knob() {
        use clap::CommandFactory;
        let help = Cli::command().render_long_help().to_string();
        for flag in [
            "--rom",
            "--shard-root",
            "--boot-context",
            "--recomp",
            "--render",
            "--audio-priority",
            "--audio-priority-join-budget-ms",
            "--no-audio",
            "--hud",
            "--overscan",
            "--camera",
            "--render-scale",
            "--upscale-style",
            "--sprite-filter",
            "--anti-aliasing",
            "--screenshot-dir",
            "--cart-handle-vram",
            "--resident-sections",
            "--demo",
            "--settings",
            "--demo-frames",
            "--demo-zoom-fill",
            "--present-cache",
            "--frame-dump",
            "--config",
            "--print-config",
        ] {
            assert!(help.contains(flag), "--help does not mention {flag}");
        }
        // Each flag names the environment variable it replaces, so a script
        // author reading --help can find the migration without a second doc.
        for env_name in [
            "FN64_RENDER",
            "FN64_RECOMP",
            "FN64_HUD",
            "FN64_NO_AUDIO",
            "FN64_BOOT_CONTEXT",
        ] {
            assert!(help.contains(env_name), "--help does not name {env_name}");
        }
    }

    /// clap rejects a value that is not one of the lane/backend spellings,
    /// rather than falling back to a default the user did not ask for.
    #[test]
    fn an_unknown_backend_is_rejected_not_defaulted() {
        assert!(Cli::try_parse_from(["fn64", "--render", "vulkan"]).is_err());
        assert!(Cli::try_parse_from(["fn64", "--recomp", "cpp"]).is_err());
        assert_eq!(
            Cli::parse_from(["fn64", "--sprite-filter", "smart-2d"]).sprite_filter,
            Some(SpriteFilter::Smart2d)
        );
        assert_eq!(
            Cli::parse_from(["fn64", "--sprite-filter", "smart2d"]).sprite_filter,
            Some(SpriteFilter::Smart2d)
        );
    }

    /// `--recomp` reports the COMPILED lane, never a request. Precedence does
    /// not apply to it: `build.rs` already decided, and a `Knobs` that claimed
    /// otherwise would let `--print-config` say `rs` for a C-lane binary.
    #[test]
    fn the_recomp_lane_is_the_compiled_one_whatever_was_asked_for() {
        let knobs = Knobs::resolve(
            Cli::parse_from(["fn64", "--recomp", COMPILED_RECOMP_LANE.as_str()]),
            None,
            // An env var naming the OTHER lane must not move it either.
            |name| (name == "FN64_RECOMP").then(|| other_lane().as_str().to_string()),
        );
        assert_eq!(knobs.recomp, COMPILED_RECOMP_LANE);
    }

    /// An EXPLICIT `--recomp` naming the lane this binary is NOT is a loud
    /// failure: the flag cannot change the linked bodies, so accepting it
    /// would be a knob that looks live and does nothing.
    #[test]
    #[should_panic(expected = "was BUILT on the")]
    fn asking_for_the_other_lane_fails_loudly() {
        Knobs::resolve(
            Cli::parse_from(["fn64", "--recomp", other_lane().as_str()]),
            None,
            |_| None,
        );
    }

    /// A `fn64.toml` key is an explicit claim too -- someone wrote it down --
    /// so it asserts on the same terms as the flag.
    #[test]
    #[should_panic(expected = "was BUILT on the")]
    fn a_config_file_naming_the_other_lane_fails_loudly() {
        Knobs::resolve(
            Cli::parse_from(["fn64"]),
            Some(FileConfig {
                recomp: Some(other_lane()),
                ..FileConfig::default()
            }),
            |_| None,
        );
    }

    /// An INHERITED `FN64_RECOMP` is ambient state, not a claim. It is
    /// exported by documented workflows (docs/FAST-LOOP.md) and by the build
    /// itself, so a shell launched from that session legitimately sees a value
    /// that no longer describes the binary. It must WARN and continue --
    /// panicking would break those workflows to punish the user for an
    /// environment they were told to set.
    #[test]
    fn an_inherited_recomp_naming_the_other_lane_warns_and_continues() {
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, |name| {
            (name == "FN64_RECOMP").then(|| other_lane().as_str().to_string())
        });
        assert_eq!(
            knobs.recomp, COMPILED_RECOMP_LANE,
            "the compiled lane still wins"
        );
    }

    /// The env compat layer must not be able to launder a disagreeing value
    /// into a passing assertion either: an inherited value that AGREES is
    /// simply silent.
    #[test]
    fn an_inherited_recomp_naming_the_compiled_lane_is_silent() {
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, |name| {
            (name == "FN64_RECOMP").then(|| COMPILED_RECOMP_LANE.as_str().to_string())
        });
        assert_eq!(knobs.recomp, COMPILED_RECOMP_LANE);
    }

    /// The bare `ROM` variable is the LAST rung of the ROM chain -- the
    /// build-time intake contract has always used it, so it must keep working
    /// -- but the prefixed `FN64_ROM` outranks it, and a flag outranks both.
    #[test]
    fn the_bare_rom_variable_is_the_last_rung() {
        let env = |name: &str| match name {
            "FN64_ROM" => Some("/prefixed.z64".to_string()),
            "ROM" => Some("/bare.z64".to_string()),
            _ => None,
        };

        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, |name| {
            (name == "ROM").then(|| "/bare.z64".to_string())
        });
        assert_eq!(
            knobs.rom.unwrap(),
            PathBuf::from("/bare.z64"),
            "bare ROM alone must still work -- every runner script uses it"
        );

        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, env);
        assert_eq!(
            knobs.rom.unwrap(),
            PathBuf::from("/prefixed.z64"),
            "FN64_ROM outranks the unprefixed name"
        );

        let knobs = Knobs::resolve(Cli::parse_from(["fn64", "--rom", "/flag.z64"]), None, env);
        assert_eq!(knobs.rom.unwrap(), PathBuf::from("/flag.z64"));
    }

    /// Whichever lane this test binary was not compiled on.
    fn other_lane() -> RecompLane {
        match COMPILED_RECOMP_LANE {
            RecompLane::Rs => RecompLane::C,
            RecompLane::C => RecompLane::Rs,
        }
    }

    /// The shard root is searched FIRST, so a game package can ship its own
    /// `fn64.toml` and have it beat the user's global one.
    #[test]
    fn the_shard_root_config_is_searched_before_the_global_one() {
        let paths = config_search_paths(Some(std::path::Path::new("/shard")));
        assert_eq!(
            paths.first().unwrap(),
            std::path::Path::new("/shard/fn64.toml")
        );
        assert!(
            paths.len() > 1,
            "the global config directory is still searched"
        );
    }

    /// A malformed default/searched `fn64.toml` must NOT panic on startup: it
    /// warns, falls back to defaults, and leaves the user's file untouched on
    /// disk so corrupt edits or downgrade glitches never destroy their file.
    #[test]
    fn a_malformed_searched_config_falls_back_to_defaults_without_clobbering_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fn64.toml");
        let raw = "render = [not toml\n";
        std::fs::write(&path, raw).expect("write");
        assert!(load_file_config(None, Some(dir.path())).is_none());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            raw,
            "malformed searched fn64.toml must remain untouched on disk"
        );
    }

    /// Explicit `--config <path>` with broken TOML syntax still fails loudly.
    #[test]
    #[should_panic(expected = "is malformed")]
    fn a_malformed_explicit_config_is_fatal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("custom.toml");
        std::fs::write(&path, "render = [not toml\n").expect("write");
        load_file_config(Some(&path), None);
    }

    /// Unknown keys in `fn64.toml` are tolerated for forward/backward
    /// compatibility across upgrades and reported cleanly instead of crashing.
    #[test]
    fn an_unknown_config_key_is_ignored_and_reported_instead_of_panicking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fn64.toml");
        let raw = "renderer = \"wgpu\"\nrender = \"reference\"\n";
        std::fs::write(&path, raw).expect("write");

        let parsed = parse_file_config(raw).expect("unknown key must not fail parse");
        assert_eq!(parsed.config.render, Some(RenderBackendKind::Reference));
        assert_eq!(parsed.ignored_keys, vec!["renderer".to_owned()]);

        let loaded = load_file_config(None, Some(dir.path())).expect("loads cleanly");
        assert_eq!(loaded.render, Some(RenderBackendKind::Reference));
    }

    /// The searched file is still OPTIONAL: not having one is the normal case
    /// and must resolve to the defaults without complaint. Only a file that
    /// EXISTS and is broken is fatal.
    ///
    /// Asserted through the search-path list rather than by calling
    /// `load_file_config` on an empty directory: that would fall through to
    /// the real `dirs::config_dir()`, so the test would pass or fail on
    /// whether the developer running it happens to have a personal
    /// `fn64.toml`. What is actually under test is that an absent file is not
    /// an error, and the fatal cases above already prove a present-and-broken
    /// one is.
    #[test]
    fn a_missing_searched_config_is_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let candidate = &config_search_paths(Some(dir.path()))[0];
        assert_eq!(candidate, &dir.path().join("fn64.toml"));
        assert!(
            !candidate.exists(),
            "the shard-root candidate is absent, which must not be an error"
        );
        assert!(std::fs::read_to_string(candidate).is_err());
    }

    /// Resolve with exactly one `FN64_*` variable visible.
    fn wgpu_knobs_with(name: &'static str, value: &'static str) -> fn64_render_wgpu::WgpuKnobs {
        Knobs::resolve(Cli::parse_from(["fn64"]), None, move |queried| {
            (queried == name).then(|| value.to_string())
        })
        .render
        .wgpu
    }

    /// Every one of the seven wgpu knobs must still be reachable from its
    /// historic `FN64_*` name.
    ///
    /// This is the regression the first cut of task 2.2b shipped: `resolve`
    /// hardcoded `WgpuKnobs::default()`, so all seven variables silently did
    /// nothing. Nothing failed -- the run just quietly ignored the setting,
    /// which for a diagnostic knob means the operator reads a report from an
    /// instrument that was never armed. One assertion per field, so a knob
    /// dropped from the chain cannot hide behind its six neighbours.
    #[test]
    fn every_wgpu_knob_is_still_reachable_from_its_historic_env_name() {
        let d = fn64_render_wgpu::WgpuKnobs::default();

        // The six `env_exact_one` knobs: absent is false, so "1" flips them.
        assert!(!d.gpu_triangle_draw);
        assert!(wgpu_knobs_with("FN64_GPU_TRIANGLE_DRAW", "1").gpu_triangle_draw);

        assert!(!d.diagnostic_tmem_projection);
        assert!(wgpu_knobs_with("FN64_DIAGNOSTIC_TMEM_PROJECTION", "1").diagnostic_tmem_projection);

        assert!(!d.compute_raster_probe);
        assert!(wgpu_knobs_with("FN64_COMPUTE_RASTER_PROBE", "1").compute_raster_probe);

        assert!(!d.compute_raster_chain_probe);
        assert!(wgpu_knobs_with("FN64_COMPUTE_RASTER_CHAIN_PROBE", "1").compute_raster_chain_probe);

        assert!(!d.compute_raster_replace);
        assert!(wgpu_knobs_with("FN64_COMPUTE_RASTER_REPLACE", "1").compute_raster_replace);

        assert!(!d.raw_dpc_task_compute);
        assert!(wgpu_knobs_with("FN64_RAW_DPC_TASK_COMPUTE", "1").raw_dpc_task_compute);

        // The one `env_default_one` knob: absent is TRUE, so "0" is what
        // proves the arm is wired. Testing it with "1" would pass even if the
        // chain were missing entirely.
        assert!(d.raw_dpc_task_cpu_color_batch);
        assert!(
            !wgpu_knobs_with("FN64_RAW_DPC_TASK_CPU_COLOR_BATCH", "0").raw_dpc_task_cpu_color_batch,
            "the default-ON knob must be switchable OFF from its variable"
        );
        assert_eq!(
            d.dpc_readback_mode,
            fn64_render_wgpu::DpcReadbackMode::MaterializeHostDigest
        );
    }

    #[test]
    fn dpc_readback_mode_resolves_from_wgpu_toml_table() {
        let file: FileConfig =
            toml::from_str("[wgpu]\ndpc-readback-mode = \"deferred-gpu-resident\"\n")
                .expect("parse [wgpu].dpc-readback-mode");
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert_eq!(
            knobs.render.wgpu.dpc_readback_mode,
            fn64_render_wgpu::DpcReadbackMode::DeferredGpuResident
        );
    }

    /// A `[wgpu]` file key beats the environment, matching every other knob's
    /// precedence.
    #[test]
    fn a_wgpu_file_key_beats_the_environment() {
        let file = FileConfig {
            wgpu: FileWgpu {
                compute_raster_replace: Some(false),
                raw_dpc_task_cpu_color_batch: Some(false),
                ..FileWgpu::default()
            },
            ..FileConfig::default()
        };
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |name| {
            matches!(
                name,
                "FN64_COMPUTE_RASTER_REPLACE" | "FN64_RAW_DPC_TASK_CPU_COLOR_BATCH"
            )
            .then(|| "1".to_string())
        });
        assert!(
            !knobs.render.wgpu.compute_raster_replace,
            "the file must beat the environment"
        );
        assert!(
            !knobs.render.wgpu.raw_dpc_task_cpu_color_batch,
            "including for the default-ON knob"
        );
    }

    /// A malformed value is a LOUD error, exactly as `env_exact_one` was.
    ///
    /// `env_exact_one` panicked on anything but "0"/"1". Accepting a typo as
    /// "off" would be the silent fallback this task exists to remove: the run
    /// proceeds, the instrument is disarmed, and the report looks the same as
    /// one from a run where the knob was legitimately off.
    #[test]
    fn a_malformed_wgpu_value_is_a_loud_error() {
        for bad in ["true", "yes", "on", "2", " 1", "01"] {
            let outcome = std::panic::catch_unwind(|| {
                Knobs::resolve(Cli::parse_from(["fn64"]), None, move |name| {
                    (name == "FN64_COMPUTE_RASTER_REPLACE").then(|| bad.to_string())
                })
            });
            assert!(
                outcome.is_err(),
                "FN64_COMPUTE_RASTER_REPLACE={bad:?} must be rejected, not silently ignored"
            );
        }
    }

    /// The same strictness applies to the default-ON knob, whose absent case
    /// differs but whose parsing does not.
    #[test]
    fn a_malformed_default_on_wgpu_value_is_also_a_loud_error() {
        let outcome = std::panic::catch_unwind(|| {
            Knobs::resolve(Cli::parse_from(["fn64"]), None, |name| {
                (name == "FN64_RAW_DPC_TASK_CPU_COLOR_BATCH").then(|| "false".to_string())
            })
        });
        assert!(outcome.is_err());
    }

    /// With nothing set anywhere, every wgpu knob is the backend's own
    /// documented default -- the values `WgpuKnobs::default()` pins and
    /// fn64-render-wgpu's own tests assert against the deleted helpers.
    #[test]
    fn nothing_set_leaves_every_wgpu_knob_at_the_backend_default() {
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, |_| None);
        assert_eq!(
            knobs.render.wgpu,
            fn64_render_wgpu::WgpuKnobs::default(),
            "resolve must not invent a policy the backend does not document"
        );
    }

    #[test]
    fn game_sha_section_beats_global_video_and_loses_to_cli_and_roundtrips() {
        let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let toml_text = format!(
            "[video]\n\
             camera = \"original\"\n\
             render-scale = \"2x\"\n\
             overscan = 1\n\
             \n\
             [game.\"{sha}\"]\n\
             camera = \"widescreen\"\n\
             render-scale = \"4x\"\n\
             overscan = 3\n\
             \n\
             [game.\"{sha}\".settings]\n\
             draw-distance = 2\n"
        );
        let parsed: FileConfig = toml::from_str(&toml_text).expect("valid fn64.toml");
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(parsed), |_| None);

        let for_game = knobs.video_for_game(sha);
        assert_eq!(for_game.camera, Some(CameraAspect::Widescreen));
        assert_eq!(for_game.render_scale, Some(RenderResolution::Quadruple));
        assert_eq!(for_game.overscan, Some(3));

        // Round-trip through --print-config TOML preserves [game.<sha256>].
        let printed = knobs.to_toml();
        let reparsed: FileConfig = toml::from_str(&printed).expect("reparse printed toml");
        let rt_knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(reparsed), |_| None);
        assert_eq!(rt_knobs.games, knobs.games);

        // CLI flag beats [game.<sha256>].
        let parsed_cli: FileConfig = toml::from_str(&toml_text).expect("valid fn64.toml");
        let cli_wins = Knobs::resolve(
            Cli::parse_from(["fn64", "--camera", "original", "--render-scale", "1x"]),
            Some(parsed_cli),
            |_| None,
        );
        let cli_game = cli_wins.video_for_game(sha);
        assert_eq!(cli_game.camera, Some(CameraAspect::Original));
        assert_eq!(cli_game.render_scale, Some(RenderResolution::Native));
        assert_eq!(cli_game.overscan, Some(3));
    }

    #[test]
    fn malformed_and_uppercase_game_sha_keys_normalize_or_skip_without_panicking() {
        let lower_sha = "a1b2c3d4".repeat(8);
        let upper_sha = lower_sha.to_ascii_uppercase();
        let collide_lower = "f0e1d2c3".repeat(8);
        let collide_upper = collide_lower.to_ascii_uppercase();
        let toml_text = format!(
            r#"
[game.defaults]
camera = "widescreen"

[game.not-a-sha]
overscan = 7

[game."{upper_sha}"]
camera = "widescreen"
render-scale = "2x"
overscan = 4

[game."{upper_sha}".settings]
controller-pak = true

[game."{collide_upper}"]
overscan = 9

[game."{collide_lower}"]
overscan = 2
"#
        );
        let parsed: FileConfig = toml::from_str(&toml_text).expect("parses table");
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(parsed), |_| None);

        assert!(!knobs.games.contains_key("defaults"));
        assert!(!knobs.games.contains_key("not-a-sha"));
        assert!(!knobs.games.contains_key(&upper_sha));
        assert_eq!(
            knobs.video_for_game(&lower_sha).camera,
            Some(CameraAspect::Widescreen)
        );
        assert_eq!(
            knobs.video_for_game(&lower_sha).render_scale,
            Some(RenderResolution::Double)
        );
        assert_eq!(knobs.video_for_game(&lower_sha).overscan, Some(4));
        assert_eq!(
            knobs
                .game_settings(&lower_sha)
                .and_then(|s| s.get("controller-pak")),
            Some(&toml::Value::Boolean(true))
        );
        // Exact lowercase entry wins deterministically on case collision.
        assert_eq!(knobs.video_for_game(&collide_lower).overscan, Some(2));
    }

    #[test]
    fn empty_profile_dir_is_a_cli_error() {
        for args in [&["--profile-dir", ""][..], &["--profile-dir="][..]] {
            let error = Cli::try_parse_from(["fn64"].iter().chain(args)).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
            assert!(error.to_string().contains("--profile-dir"));
        }
    }

    #[test]
    fn profile_dir_isolates_config_search_and_persisted_configs() {
        let tmp = tempfile::tempdir().unwrap();
        let peer_a = tmp.path().join("peer-a");
        let peer_b = tmp.path().join("peer-b");

        let paths_a = config_search_paths_with_profile(Some(&peer_a), Some(tmp.path()));
        assert_eq!(paths_a, vec![peer_a.join("config").join("fn64.toml")]);

        let profile_a = crate::profile_paths::ProfilePaths::resolve(Some(&peer_a));
        let profile_b = crate::profile_paths::ProfilePaths::resolve(Some(&peer_b));
        let mut vid_a = crate::video_config::VideoConfig::load_in(profile_a.config_dir(), None);
        vid_a.overscan = 7;
        vid_a.save();

        let vid_a_reloaded =
            crate::video_config::VideoConfig::load_in(profile_a.config_dir(), None);
        let vid_b = crate::video_config::VideoConfig::load_in(profile_b.config_dir(), None);
        assert_eq!(vid_a_reloaded.overscan, 7);
        assert_eq!(
            vid_b.overscan,
            crate::video_config::DEFAULT_OVERSCAN,
            "peer-b must not see peer-a's video.toml"
        );

        let mut in_a = crate::input_map::InputConfig::load_in(profile_a.config_dir());
        in_a.deadzone = 0.33;
        in_a.save();
        assert_eq!(
            crate::input_map::InputConfig::load_in(profile_a.config_dir()).deadzone,
            0.33
        );
        assert_eq!(
            crate::input_map::InputConfig::load_in(profile_b.config_dir()).deadzone,
            0.15
        );
    }

    #[test]
    fn legacy_video_and_input_toml_import_once_into_fn64_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path();
        let sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let mut legacy_video = crate::video_config::VideoConfig {
            overscan: 4,
            hud: true,
            ..Default::default()
        };
        legacy_video
            .game_cameras
            .insert(sha.to_owned(), CameraAspect::Widescreen);
        legacy_video
            .game_resolutions
            .insert(sha.to_owned(), RenderResolution::Quadruple);
        std::fs::write(
            cfg.join("video.toml"),
            toml::to_string_pretty(&legacy_video).unwrap(),
        )
        .unwrap();
        std::fs::write(
            cfg.join("input.toml"),
            toml::to_string_pretty(&crate::input_map::InputConfig::default()).unwrap(),
        )
        .unwrap();

        let first = import_legacy_configs_once(cfg).unwrap();
        assert!(matches!(
            first,
            LegacyConfigImport::Imported {
                video_imported: true,
                input_imported: true,
                games_imported: 1,
                ..
            }
        ));

        let imported_text = std::fs::read_to_string(cfg.join("fn64.toml")).unwrap();
        let parsed: FileConfig = toml::from_str(&imported_text).expect("imported fn64.toml parses");
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(parsed), |_| None);
        assert_eq!(knobs.video.overscan, Some(4));
        assert_eq!(knobs.video.hud, Some(true));
        let per_game = knobs.video_for_game(sha);
        assert_eq!(per_game.camera, Some(CameraAspect::Widescreen));
        assert_eq!(per_game.render_scale, Some(RenderResolution::Quadruple));

        // Second run does not overwrite an existing fn64.toml.
        std::fs::write(cfg.join("fn64.toml"), "# user edited\n").unwrap();
        assert_eq!(
            import_legacy_configs_once(cfg).unwrap(),
            LegacyConfigImport::AlreadyPresent
        );
        assert_eq!(
            std::fs::read_to_string(cfg.join("fn64.toml")).unwrap(),
            "# user edited\n"
        );
    }

    #[test]
    fn imported_video_settings_remain_editable_across_relaunch() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path();
        let sha = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

        // 1. Start with a legacy video.toml and run one-time import.
        let mut legacy = crate::video_config::VideoConfig {
            overscan: 4,
            hud: true,
            upscale_style: UpscaleStyle::NativeMatch,
            ..Default::default()
        };
        legacy
            .game_cameras
            .insert(sha.to_owned(), CameraAspect::Widescreen);
        std::fs::write(
            cfg.join("video.toml"),
            toml::to_string_pretty(&legacy).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            import_legacy_configs_once(cfg).unwrap(),
            LegacyConfigImport::Imported {
                video_imported: true,
                ..
            }
        ));

        // 2. First launch loads from fn64.toml with no CLI flags.
        let file1: FileConfig =
            toml::from_str(&std::fs::read_to_string(cfg.join("fn64.toml")).unwrap()).unwrap();
        let mut knobs1 = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file1), |_| None);
        knobs1.config_source_path = Some(cfg.join("fn64.toml"));
        let overrides1 = knobs1.session_video_overrides_for_game(sha, Some(cfg));
        let mut video1 = crate::video_config::VideoConfig::load_in(Some(cfg), overrides1.overscan);
        video1.hud_override = overrides1.hud;
        video1.upscale_style_override = overrides1.upscale_style;
        assert!(video1.hud_visible());
        assert_eq!(video1.overscan, 4);
        assert_eq!(video1.effective_upscale_style(), UpscaleStyle::NativeMatch);
        assert_eq!(
            video1.game_cameras.get(sha).copied(),
            Some(CameraAspect::Widescreen)
        );

        // 3. Player edits settings in the UI and saves.
        video1.set_hud(false);
        video1.set_overscan(2);
        video1.set_upscale_style(UpscaleStyle::CrispHd);
        video1
            .game_cameras
            .insert(sha.to_owned(), CameraAspect::Original);
        video1.save();

        // 4. Simulated second launch reloads fn64.toml — edits MUST persist!
        let file2: FileConfig =
            toml::from_str(&std::fs::read_to_string(cfg.join("fn64.toml")).unwrap()).unwrap();
        let mut knobs2 = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file2), |_| None);
        knobs2.config_source_path = Some(cfg.join("fn64.toml"));
        let overrides2 = knobs2.session_video_overrides_for_game(sha, Some(cfg));
        let mut video2 = crate::video_config::VideoConfig::load_in(Some(cfg), overrides2.overscan);
        video2.hud_override = overrides2.hud;
        video2.upscale_style_override = overrides2.upscale_style;
        assert!(!video2.hud_visible(), "HUD edit must persist across relaunch");
        assert_eq!(video2.overscan, 2, "overscan edit must persist across relaunch");
        assert_eq!(
            video2.effective_upscale_style(),
            UpscaleStyle::CrispHd,
            "upscale style edit must persist across relaunch"
        );
        assert_eq!(
            video2.game_cameras.get(sha).copied(),
            Some(CameraAspect::Original),
            "per-game camera edit must persist across relaunch"
        );
    }

    #[test]
    fn legacy_import_rejects_malformed_file_and_respects_earlier_search_path() {
        let tmp = tempfile::tempdir().unwrap();
        let bad_dir = tmp.path().join("bad");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("video.toml"), "not valid = [toml").unwrap();
        let err = import_legacy_configs_once(&bad_dir).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            !bad_dir.join("fn64.toml").exists(),
            "malformed legacy file must not write a partial fn64.toml"
        );

        // An existing fn64.toml earlier in search_paths suppresses import.
        let earlier = tmp.path().join("earlier").join("fn64.toml");
        std::fs::create_dir_all(earlier.parent().unwrap()).unwrap();
        std::fs::write(&earlier, "# existing\n").unwrap();
        let later_dir = tmp.path().join("later");
        std::fs::create_dir_all(&later_dir).unwrap();
        std::fs::write(
            later_dir.join("video.toml"),
            toml::to_string_pretty(&crate::video_config::VideoConfig::default()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            import_legacy_configs_once_checked(
                &later_dir,
                &[earlier, later_dir.join("fn64.toml")],
            )
            .unwrap(),
            LegacyConfigImport::AlreadyPresent
        );
        assert!(!later_dir.join("fn64.toml").exists());
    }

    #[test]
    fn boot_knobs_use_declared_manifest_and_allow_override_when_undeclared() {
        const SHA: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        static INPUTS: [fn64_boot_harness::AcceptedRomInput; 1] =
            [fn64_boot_harness::AcceptedRomInput {
                normalized_sha256: SHA,
                transform: fn64_boot_harness::RomTransform::Identity,
            }];
        let declared_manifest = fn64_boot_harness::TitleManifest {
            title: "Custom Cart",
            normalized_rom_sha256: SHA,
            boot_context_sha256: None,
            video_profile_id: None,
            save_chip: fn64_boot_harness::CartridgeSaveChip::Eeprom16k,
            cart_handle_vram: Some(0x8008_39A0),
            resident_sections: Some(2),
            tv_standard: fn64_boot_harness::TvType::Ntsc,
            port_count: 4,
            accepted_inputs: &INPUTS,
        };
        let undeclared_manifest = fn64_boot_harness::TitleManifest {
            cart_handle_vram: None,
            resident_sections: None,
            ..declared_manifest
        };

        let defaults = Knobs::resolve(Cli::parse_from(["fn64"]), None, |_| None);
        assert_eq!(
            defaults.boot.effective_cart_handle_vram(None),
            DEFAULT_CART_HANDLE_VRAM
        );
        assert_eq!(
            defaults
                .boot
                .effective_cart_handle_vram(Some(&declared_manifest)),
            0x8008_39A0
        );
        assert_eq!(
            defaults
                .boot
                .effective_resident_sections(Some(&declared_manifest)),
            2
        );

        let matching = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--cart-handle-vram",
                "0x800839a0",
                "--resident-sections",
                "2",
            ]),
            None,
            |_| None,
        );
        assert_eq!(
            matching
                .boot
                .effective_cart_handle_vram(Some(&declared_manifest)),
            0x8008_39A0
        );
        assert_eq!(
            matching
                .boot
                .effective_resident_sections(Some(&declared_manifest)),
            2
        );

        // When manifest leaves fields undeclared, explicit runtime overrides apply.
        let explicit = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--cart-handle-vram",
                "0x80090000",
                "--resident-sections",
                "4",
            ]),
            None,
            |_| None,
        );
        assert_eq!(
            explicit
                .boot
                .effective_cart_handle_vram(Some(&undeclared_manifest)),
            0x8009_0000
        );
        assert_eq!(
            explicit
                .boot
                .effective_resident_sections(Some(&undeclared_manifest)),
            4
        );
    }

    #[test]
    #[should_panic(expected = "cart_handle_vram override mismatch")]
    fn conflicting_cli_cart_handle_vs_declared_manifest_panics_loudly() {
        const SHA: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        static INPUTS: [fn64_boot_harness::AcceptedRomInput; 1] =
            [fn64_boot_harness::AcceptedRomInput {
                normalized_sha256: SHA,
                transform: fn64_boot_harness::RomTransform::Identity,
            }];
        let manifest = fn64_boot_harness::TitleManifest {
            title: "Custom Cart",
            normalized_rom_sha256: SHA,
            boot_context_sha256: None,
            video_profile_id: None,
            save_chip: fn64_boot_harness::CartridgeSaveChip::Eeprom16k,
            cart_handle_vram: Some(0x8008_39A0),
            resident_sections: Some(2),
            tv_standard: fn64_boot_harness::TvType::Ntsc,
            port_count: 4,
            accepted_inputs: &INPUTS,
        };
        let conflicting = Knobs::resolve(
            Cli::parse_from(["fn64", "--cart-handle-vram", "0x80090000"]),
            None,
            |_| None,
        );
        let _ = conflicting.boot.effective_cart_handle_vram(Some(&manifest));
    }

    #[test]
    fn external_config_audio_keys_flow_into_session_overrides_and_print_config() {
        let tmp = tempfile::tempdir().unwrap();
        let external_path = tmp.path().join("external.toml");
        let profile_dir = tmp.path().join("profile");
        let file: FileConfig = toml::from_str(
            "[audio]\nvolume = 0.35\nmusic-volume = 0.5\nsfx-volume = 0.8\nmuted = true\nmute-on-unfocus = true\nlimiter = true\naudio-pack = false\n",
        )
        .expect("parse [audio]");
        let mut knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        knobs.config_source_path = Some(external_path);

        let printed = knobs.to_toml();
        assert!(printed.contains("volume = 0.350"), "printed:\n{printed}");
        assert!(printed.contains("music-volume = 0.500"), "printed:\n{printed}");
        assert!(printed.contains("sfx-volume = 0.800"), "printed:\n{printed}");
        assert!(printed.contains("muted = true"), "printed:\n{printed}");
        assert!(printed.contains("mute-on-unfocus = true"), "printed:\n{printed}");
        assert!(printed.contains("limiter = true"), "printed:\n{printed}");
        assert!(printed.contains("audio-pack = false"), "printed:\n{printed}");

        let overrides = knobs.session_audio_overrides(Some(&profile_dir));
        assert_eq!(overrides.volume, Some(0.35));
        assert_eq!(overrides.music_volume, Some(0.5));
        assert_eq!(overrides.sfx_volume, Some(0.8));
        assert_eq!(overrides.muted, Some(true));
        assert_eq!(overrides.mute_on_unfocus, Some(true));
        assert_eq!(overrides.limiter, Some(true));
        assert_eq!(overrides.audio_pack, Some(false));

        // When loaded from the user's own profile fn64.toml, session overrides stay empty
        // so in-app edits in Settings persist cleanly instead of freezing.
        knobs.config_source_path = Some(profile_dir.join("fn64.toml"));
        assert_eq!(
            knobs.session_audio_overrides(Some(&profile_dir)),
            crate::audio_config::AudioOverrides::default()
        );
    }

    #[test]
    fn workshop_cli_dump_exports_exact_pixels_and_flags_rt64_collisions() {
        use fn64_render_wgpu::texture_pack::*;
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let out = root.join("tiles");
        let cli = Cli::parse_from([
            "fn64",
            "--dump-textures",
            out.to_str().unwrap(),
            "--watch-textures",
        ]);
        let knobs = Knobs::resolve(cli, None, |_| None);
        assert_eq!(knobs.debug.rt64_dump_dir.as_ref(), Some(&out));
        assert!(knobs.debug.watch_textures);
        assert!(!knobs.to_toml().contains("dump-textures"));
        let pack = TexturePackControl::new();
        let rom = RomSha256::try_new("1".repeat(64)).unwrap();
        pack.configure(TexturePackConfig::for_rom(&root, &rom))
            .unwrap();
        pack.set_rt64_dump_dir(knobs.debug.rt64_dump_dir.unwrap())
            .unwrap();
        let mut tmem = TmemGpuProjection {
            bytes: [0; 4096],
            validity_words: [u32::MAX; 128],
        };
        let tile = TileBindingParams {
            bound: 1,
            format: 4,
            high_s: 2 << 2,
            line_words: 1,
            ..TileBindingParams::unbound()
        };
        let (original, _) = decode_tmem_tile(&tmem, tile).unwrap();
        let id = compute_admitted_rt64_v5_hash(&tmem, tile).unwrap().to_hex();
        let png = out.join(format!("{id}.png"));
        let manifest = || {
            assert!(pack.flush_dumps(Duration::from_secs(5)));
            let data = std::fs::read(out.join("rt64-associations.json")).unwrap();
            serde_json::from_slice::<serde_json::Value>(&data).unwrap()
        };
        pack.enqueue_bound_tile_for_dump(&tmem, tile, original.hash(), original.clone());
        for _ in 0..10 {
            assert_eq!(
                pack.enqueue_raw_tile_for_dump(&tmem, tile),
                DumpEnqueueStatus::AlreadySeen
            );
        }
        let first = manifest();
        let rows = first["associations"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0],
            serde_json::json!({
                "rt64_v5": id, "fn64": original.hash().to_hex(), "format": 4,
                "width": 3, "height": 1, "bit_depth": 4, "tlut_hash": null,
                "ambiguous": false, "unresolved": false
            })
        );
        assert_eq!(
            decode_png_strict(&std::fs::read(&png).unwrap()).unwrap(),
            original
        );

        // v5 omits the last nibble of an odd-width I4 tile.
        tmem.bytes[1] = 0xf0;
        assert_eq!(
            compute_admitted_rt64_v5_hash(&tmem, tile).unwrap().to_hex(),
            id
        );
        pack.enqueue_raw_tile_for_dump(&tmem, tile);
        let second = manifest();
        assert_eq!(second["associations"].as_array().unwrap().len(), 1);
        assert_eq!(second["associations"][0]["ambiguous"], true);
        assert_eq!(second["associations"][0]["unresolved"], true);
        assert_eq!(
            decode_png_strict(&std::fs::read(png).unwrap()).unwrap(),
            original
        );
        assert_eq!(pack.stats().dumped_count, 1);
    }

    #[test]
    fn workshop_flags_are_opt_in_and_rejected_in_netplay() {
        let defaults = Knobs::resolve(Cli::parse_from(["fn64"]), None, |_| None);
        assert!(!defaults.debug.watch_textures);
        assert!(defaults.debug.rt64_dump_dir.is_none());
        let session = r#"[netplay]
role = "host"
bind = "127.0.0.1:7000"
peer = "127.0.0.1:7001"
session = "0123456789abcdef0123456789abcdef"
"#;
        for args in [
            vec!["fn64", "--dump-textures", "tiles"],
            vec!["fn64", "--watch-textures"],
        ] {
            let knobs = Knobs::resolve(
                Cli::parse_from(&args),
                Some(toml::from_str(session).unwrap()),
                |_| None,
            );
            assert_eq!(
                knobs.check_launch_mode(),
                Err(LaunchConflict::NetplayWith(args[1]))
            );
        }
    }

    #[test]
    fn debug_knobs_resolve_from_cli_and_toml_without_env_vars_and_reject_record_plus_replay() {
        let defaults = Knobs::resolve(Cli::parse_from(["fn64"]), None, |_| Some("1".into()));
        assert!(!defaults.debug.ui);
        assert!(!defaults.debug.dump_textures);
        assert!(defaults.debug.hd_textures);
        assert_eq!(defaults.debug.record_flight, None);
        assert_eq!(defaults.debug.replay_flight, None);

        let file: FileConfig = toml::from_str(
            "[debug]\nui = true\ndump-textures = true\nhd-textures = false\nrecord-flight = \"/tmp/a.json\"\n",
        )
        .expect("parse [debug]");
        let from_file = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert!(from_file.debug.ui);
        assert!(from_file.debug.dump_textures);
        assert!(!from_file.debug.hd_textures);
        assert_eq!(
            from_file.debug.record_flight,
            Some(PathBuf::from("/tmp/a.json"))
        );
        assert_eq!(from_file.check_launch_mode(), Ok(()));
        let printed = from_file.to_toml();
        assert!(printed.contains("[debug]\nui = true\n"), "printed:\n{printed}");
        assert!(
            printed.contains("dump-textures = true\n"),
            "printed:\n{printed}"
        );
        assert!(
            printed.contains("hd-textures = false\n"),
            "printed:\n{printed}"
        );

        let cli_override = Knobs::resolve(
            Cli::parse_from(["fn64", "--dump-textures", "--hd-textures", "false"]),
            None,
            |_| None,
        );
        assert!(cli_override.debug.dump_textures);
        assert!(!cli_override.debug.hd_textures);

        // CLI record-flight overrides file; CLI replay-flight + file record-flight conflicts loudly.
        let file2: FileConfig =
            toml::from_str("[debug]\nrecord-flight = \"/tmp/a.json\"\n").unwrap();
        let conflict = Knobs::resolve(
            Cli::parse_from(["fn64", "--replay-flight", "/tmp/b.json"]),
            Some(file2),
            |_| None,
        );
        assert_eq!(
            conflict.check_launch_mode(),
            Err(LaunchConflict::RecordAndReplayFlight)
        );

        // --export-video requires --replay-flight and resolves cleanly alongside
        // --export-video-max-fields and --ffmpeg-bin from CLI or fn64.toml.
        let export_without_replay = Knobs::resolve(
            Cli::parse_from(["fn64", "--export-video", "/tmp/out.mp4"]),
            None,
            |_| None,
        );
        assert_eq!(
            export_without_replay.check_launch_mode(),
            Err(LaunchConflict::ExportVideoWithoutReplayFlight)
        );

        let export_ok = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--replay-flight",
                "/tmp/in.json",
                "--export-video",
                "/tmp/out.webm",
                "--export-video-max-fields",
                "120",
                "--ffmpeg-bin",
                "/opt/homebrew/bin/ffmpeg",
            ]),
            None,
            |_| None,
        );
        assert_eq!(export_ok.check_launch_mode(), Ok(()));
        assert_eq!(
            export_ok.debug.export_video,
            Some(PathBuf::from("/tmp/out.webm"))
        );
        assert_eq!(export_ok.debug.export_video_max_fields, Some(120));
        assert_eq!(
            export_ok.debug.ffmpeg_bin,
            Some(PathBuf::from("/opt/homebrew/bin/ffmpeg"))
        );
        let export_toml = export_ok.to_toml();
        assert!(export_toml.contains("export-video = \"/tmp/out.webm\""));
        assert!(export_toml.contains("export-video-max-fields = 120"));
        assert!(export_toml.contains("ffmpeg-bin = \"/opt/homebrew/bin/ffmpeg\""));

        let export_with_demo = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--replay-flight",
                "/tmp/in.json",
                "--export-video",
                "/tmp/out.mp4",
                "--demo",
            ]),
            None,
            |_| None,
        );
        assert_eq!(
            export_with_demo.check_launch_mode(),
            Err(LaunchConflict::ExportVideoWith("--demo"))
        );

        let orphan_max_fields: FileConfig =
            toml::from_str("[debug]\nexport-video-max-fields = 60\n").unwrap();
        let orphan_knobs = Knobs::resolve(
            Cli::parse_from(["fn64"]),
            Some(orphan_max_fields),
            |_| None,
        );
        assert_eq!(
            orphan_knobs.check_launch_mode(),
            Err(LaunchConflict::ExportVideoOptionWithoutExportVideo(
                "--export-video-max-fields"
            ))
        );

        let orphan_ffmpeg: FileConfig =
            toml::from_str("[debug]\nffmpeg-bin = \"/usr/bin/ffmpeg\"\n").unwrap();
        let orphan_ffmpeg_knobs = Knobs::resolve(
            Cli::parse_from(["fn64"]),
            Some(orphan_ffmpeg),
            |_| None,
        );
        assert_eq!(
            orphan_ffmpeg_knobs.check_launch_mode(),
            Err(LaunchConflict::ExportVideoOptionWithoutExportVideo(
                "--ffmpeg-bin"
            ))
        );
    }

    #[test]
    fn automatic_native_builds_default_on_and_the_switch_keeps_other_settings() {
        let knobs = |text: &str| {
            let file = toml::from_str(text).unwrap();
            Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None)
        };
        let default = knobs("");
        assert_eq!(
            default.native,
            NativeKnobs {
                automatic: true,
                beside_game: BesideGame::Hold,
                play_while_building: false,
                concurrency: fn64_ui::couch::BuildConcurrency::Auto,
            }
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fn64.toml");
        std::fs::write(
            &file,
            "[native]\nbeside-game = \"background\"\n[audio]\nmuted = true\n",
        )
        .unwrap();
        for on in [false, true] {
            save_automatic_native(&file, on).unwrap();
            let saved = knobs(&std::fs::read_to_string(&file).unwrap());
            assert_eq!(saved.native.automatic, on);
            assert_eq!(saved.native.beside_game, BesideGame::Background);
            assert_eq!(saved.audio.muted, Some(true));
            assert_eq!(knobs(&saved.to_toml()).native, saved.native);
        }
        std::fs::write(&file, "native = [").unwrap();
        assert!(save_automatic_native(&file, true).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "native = [");
    }

    #[test]
    fn play_while_building_persists_with_alias_and_cli_precedence() {
        let knobs = |args: &[&str], text: &str| {
            let file = toml::from_str(text).unwrap();
            let argv = std::iter::once("fn64").chain(args.iter().copied());
            Knobs::resolve(Cli::parse_from(argv), Some(file), |_| None)
        };
        // Default: Build-First Native AOT (wait for cold build before launch).
        let default = knobs(&[], "");
        assert!(!default.native.play_while_building);
        assert!(!default.effective_play_while_building());
        assert!(knobs(&["--no-build-first"], "").effective_play_while_building());
        assert!(!knobs(&["--build-first"], "").effective_play_while_building());

        // Both kebab-case and snake_case keys deserialize cleanly from fn64.toml.
        for snippet in [
            "[native]\nplay-while-building = true\n",
            "[native]\nplay_while_building = true\n",
        ] {
            let saved = knobs(&[], snippet);
            assert!(saved.native.play_while_building, "{snippet}");
            assert!(saved.effective_play_while_building(), "{snippet}");
            // CLI `--build-first` overrides TOML `play-while-building = true`.
            assert!(!knobs(&["--build-first"], snippet).effective_play_while_building());
            // CLI `--no-native` overrides both TOML and `--no-build-first`.
            assert!(!knobs(&["--no-native"], snippet).effective_play_while_building());
            assert!(
                !knobs(&["--no-native", "--no-build-first"], snippet)
                    .effective_play_while_building()
            );
        }
        // CLI `--no-build-first` overrides TOML `play-while-building = false`.
        assert!(
            knobs(&["--no-build-first"], "[native]\nplay-while-building = false\n")
                .effective_play_while_building()
        );

        // Saving keeps unrelated settings and canonicalizes snake_case alias.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fn64.toml");
        std::fs::write(
            &file,
            "[native]\nautomatic = false\nplay_while_building = true\n[audio]\nmuted = true\n",
        )
        .unwrap();
        save_play_while_building(&file, false).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("play_while_building"), "{text}");
        let reloaded = knobs(&[], &text);
        assert!(!reloaded.native.automatic);
        assert!(!reloaded.native.play_while_building);
        assert_eq!(reloaded.audio.muted, Some(true));
        assert_eq!(knobs(&[], &reloaded.to_toml()).native, reloaded.native);

        save_play_while_building(&file, true).unwrap();
        assert!(knobs(&[], &std::fs::read_to_string(&file).unwrap())
            .native
            .play_while_building);

        // Malformed fn64.toml is refused without clobbering.
        std::fs::write(&file, "native = [").unwrap();
        assert!(save_play_while_building(&file, true).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "native = [");
    }

    #[test]
    fn build_concurrency_persists_in_fn64_toml_and_accepts_string_or_integer() {
        use fn64_ui::couch::BuildConcurrency;

        let knobs = |text: &str| {
            let file: FileConfig = toml::from_str(text).unwrap();
            Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None)
        };
        assert_eq!(knobs("").native.concurrency, BuildConcurrency::Auto);

        for (snippet, expected) in [
            ("[native]\nconcurrency = \"auto\"\n", BuildConcurrency::Auto),
            ("[native]\nconcurrency = \"1\"\n", BuildConcurrency::One),
            ("[native]\nconcurrency = \"2\"\n", BuildConcurrency::Two),
            ("[native]\nconcurrency = 1\n", BuildConcurrency::One),
            ("[native]\nconcurrency = 2\n", BuildConcurrency::Two),
        ] {
            let parsed = knobs(snippet);
            assert_eq!(parsed.native.concurrency, expected, "{snippet}");
            assert_eq!(knobs(&parsed.to_toml()).native.concurrency, expected);
        }

        for bad in [
            "[native]\nconcurrency = \"3\"\n",
            "[native]\nconcurrency = 0\n",
            "[native]\nconcurrency = 4\n",
        ] {
            assert!(toml::from_str::<FileConfig>(bad).is_err(), "{bad}");
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fn64.toml");
        std::fs::write(
            &file,
            "[native]\nautomatic = false\nbeside-game = \"background\"\n[audio]\nmuted = true\n",
        )
        .unwrap();
        for mode in BuildConcurrency::ALL {
            save_build_concurrency(&file, mode).unwrap();
            let reloaded = knobs(&std::fs::read_to_string(&file).unwrap());
            assert_eq!(reloaded.native.concurrency, mode);
            assert!(!reloaded.native.automatic);
            assert_eq!(reloaded.native.beside_game, BesideGame::Background);
            assert_eq!(reloaded.audio.muted, Some(true));
        }
        std::fs::write(&file, "native = [").unwrap();
        assert!(save_build_concurrency(&file, BuildConcurrency::Two).is_err());
    }

    #[test]
    fn netplay_rejects_flight_recording_and_replay_from_cli_or_toml() {
        let netplay = "\
[netplay]
role = \"host\"
bind = \"127.0.0.1:7000\"
peer = \"127.0.0.1:7001\"
session = \"0123456789abcdef0123456789abcdef\"
";
        for (flag, key) in [
            ("--record-flight", "record-flight"),
            ("--replay-flight", "replay-flight"),
        ] {
            let file = toml::from_str(netplay).unwrap();
            let cli = Cli::parse_from(["fn64", flag, "flight.json"]);
            let knobs = Knobs::resolve(cli, Some(file), |_| None);
            assert_eq!(knobs.check_launch_mode(), Err(LaunchConflict::NetplayWith(flag)));

            let file =
                toml::from_str(&format!("{netplay}\n[debug]\n{key} = \"flight.json\"")).unwrap();
            let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
            assert_eq!(knobs.check_launch_mode(), Err(LaunchConflict::NetplayWith(flag)));
        }
    }

    #[test]
    fn netplay_relay_url_resolves_cli_over_toml_over_default_without_env_vars() {
        let default_knobs = Knobs::resolve(Cli::parse_from(["fn64"]), None, |name| {
            assert!(
                !name.contains("RELAY"),
                "netplay relay-url must not read any environment variable (saw {name})"
            );
            None
        });
        assert_eq!(default_knobs.netplay_relay_url, "wss://relay.fn64.app");
        assert!(default_knobs.netplay.is_none());

        let file: FileConfig =
            toml::from_str("[netplay]\nrelay-url = \"wss://relay.fn64.example\"\n").unwrap();
        let from_file = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert_eq!(from_file.netplay_relay_url, "wss://relay.fn64.example");
        assert!(from_file.netplay.is_none());
        assert!(from_file
            .to_toml()
            .contains("[netplay]\nrelay-url = \"wss://relay.fn64.example\"\n"));

        let file2: FileConfig =
            toml::from_str("[netplay]\nrelay-url = \"wss://relay.fn64.example\"\n").unwrap();
        let from_cli = Knobs::resolve(
            Cli::parse_from(["fn64", "--relay-url", "ws://10.0.0.5:8787"]),
            Some(file2),
            |_| None,
        );
        assert_eq!(from_cli.netplay_relay_url, "ws://10.0.0.5:8787");
    }

    #[test]
    fn netplay_session_and_relay_round_trip_in_one_table() {
        let file: FileConfig = toml::from_str(
            "\
[netplay]
role = \"host\"
bind = \"127.0.0.1:7000\"
peer = \"127.0.0.1:7001\"
session = \"0123456789abcdef0123456789abcdef\"
relay-url = \"wss://relay.fn64.example\"
",
        )
        .unwrap();
        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert!(knobs.netplay.is_some());
        assert_eq!(knobs.netplay_relay_url, "wss://relay.fn64.example");
        let printed = knobs.to_toml();
        assert_eq!(printed.matches("[netplay]").count(), 1);
        let file = toml::from_str(&printed).unwrap();
        let roundtrip = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert_eq!(roundtrip.netplay, knobs.netplay);
        assert_eq!(roundtrip.netplay_relay_url, knobs.netplay_relay_url);

        let typo = parse_file_config("[netplay]\nrelay-urll = \"ws://local\"\n")
            .expect("unknown netplay key must not fail parse");
        assert_eq!(typo.ignored_keys, vec!["netplay.relay-urll".to_owned()]);
        assert_eq!(
            typo.config.netplay.as_ref().and_then(|n| n.relay_url.as_deref()),
            None
        );
        let typo_knobs =
            Knobs::try_resolve_with_os_env(Cli::parse_from(["fn64"]), Some(typo.config), |_| None, |_| None)
                .expect("netplay table with only unknown keys must not fail startup");
        assert!(typo_knobs.netplay.is_none());
        assert_eq!(typo_knobs.netplay_relay_url, DEFAULT_RELAY_URL);

        let empty_netplay = parse_file_config("[netplay]\n")
            .expect("empty netplay table must parse cleanly");
        assert!(empty_netplay.ignored_keys.is_empty());
        let empty_knobs = Knobs::try_resolve_with_os_env(
            Cli::parse_from(["fn64"]),
            Some(empty_netplay.config),
            |_| None,
            |_| None,
        )
        .expect("empty netplay table must not fail startup");
        assert!(empty_knobs.netplay.is_none());
        assert_eq!(empty_knobs.netplay_relay_url, DEFAULT_RELAY_URL);
    }

    #[test]
    fn bare_invites_follow_the_explicit_flag_and_keep_private_fragments() {
        let link = format!("fn64://join/K7M9P2#key=join&psk={}", "ab".repeat(32));
        for url in [
            link.as_str(),
            "fn64://join/K7M9P2",
            "https://fn64.app/join/K7M9P2#key=join",
            "fn64://room/K7M9P2?key=join",
        ] {
            for args in [vec!["fn64", url], vec!["fn64", "--room-invite", url]] {
                let argv = normalize_deep_link_argv(args.into_iter().map(std::ffi::OsString::from));
                let cli = Cli::try_parse_from(argv).unwrap();
                let knobs = Knobs::resolve(cli, None, |_| None);
                assert_eq!(knobs.room_invite.as_deref(), Some(url));
                let parsed = crate::room_ui::parse_cli_or_deep_link_invite(
                    knobs.room_invite.as_deref().unwrap(),
                    DEFAULT_RELAY_URL,
                )
                .unwrap();
                assert_eq!(parsed.invite.code, "K7M9P2");
                if url == link {
                    assert_eq!(parsed.invite.join_key.as_deref(), Some("join"));
                    assert_eq!(parsed.invite.e2ee_secret, Some([0xab; 32]));
                }
            }
        }
    }

    #[test]
    fn bare_invites_preserve_relay_confirmation_and_reject_malformed_links() {
        let parse = |url: &str| {
            let argv = normalize_deep_link_argv(["fn64", url].map(std::ffi::OsString::from));
            let cli = Cli::try_parse_from(argv).unwrap();
            crate::room_ui::parse_cli_or_deep_link_invite(
                cli.room_invite.as_deref().unwrap(),
                DEFAULT_RELAY_URL,
            )
        };
        let custom = parse("fn64://join/K7M9P2#relay=wss%3A%2F%2Fcustom.example").unwrap();
        assert!(custom.requires_custom_relay_confirmation);
        for url in [
            "fn64://join/BAD01O",
            "fn64://join/K7M9P2?key=join",
            "https://fn64.app/join/K7M9P2#psk=short",
            "fn64://join/K7M9P2#relay=ws%3A%2F%2Fcustom.example",
        ] {
            assert!(parse(url).is_err());
        }
        for args in [
            vec!["fn64", "https://fn64.app.invalid/join/K7M9P2"],
            vec!["fn64", "--", "fn64://join/K7M9P2"],
            vec!["fn64", "--demo", "fn64://join/K7M9P2"],
        ] {
            let argv = normalize_deep_link_argv(args.into_iter().map(std::ffi::OsString::from));
            assert!(Cli::try_parse_from(argv).is_err());
        }
    }

    #[test]
    fn room_invite_flag_and_bare_fn64_room_deep_link_resolve_cleanly() {
        let url = "fn64://room/ABC234?key=secret&relay=wss://relay.fn64.app";
        let from_flag = Knobs::resolve(
            Cli::parse_from(["fn64", "--room-invite", url]),
            None,
            |_| None,
        );
        assert_eq!(from_flag.room_invite.as_deref(), Some(url));

        let normalized = normalize_deep_link_argv(["fn64", url].map(std::ffi::OsString::from));
        let from_bare = Knobs::resolve(Cli::parse_from(normalized), None, |_| None);
        assert_eq!(from_bare.room_invite.as_deref(), Some(url));

        let upper_url = "FN64://ROOM/ABC234?key=secret&relay=wss://relay.fn64.app";
        let normalized_upper =
            normalize_deep_link_argv(["fn64", upper_url].map(std::ffi::OsString::from));
        let from_upper = Knobs::resolve(Cli::parse_from(normalized_upper), None, |_| None);
        assert_eq!(from_upper.room_invite.as_deref(), Some(upper_url));

        // Non-room URLs or flags after `--` are left untouched.
        let untouched = normalize_deep_link_argv(
            ["fn64", "--relay-url", "ws://127.0.0.1:8787"].map(std::ffi::OsString::from),
        );
        assert_eq!(
            untouched,
            ["fn64", "--relay-url", "ws://127.0.0.1:8787"].map(std::ffi::OsString::from)
        );
    }

    #[test]
    fn post_process_knobs_resolve_cli_over_per_game_over_global_and_round_trip() {
        let sha = "a".repeat(64);
        let toml_src = format!(
            "\
[video]
msaa = \"off\"
vi-deblur = true
crt = \"scanlines\"
integer-scale = true
hdr = \"auto\"
remaster-lighting = \"subtle\"
frame-rate = \"60hz\"

[game.{sha}]
crt = \"aperture-grille\"
hdr = \"off\"
remaster-lighting = \"off\"
frame-rate = \"120hz\"
"
        );
        let file: FileConfig = toml::from_str(&toml_src).unwrap();
        let knobs = Knobs::resolve(
            Cli::parse_from(["fn64", "--msaa", "4x", "--vi-deblur", "false"]),
            Some(file),
            |_| None,
        );
        let game_video = knobs.video_for_game(&sha);
        assert_eq!(game_video.msaa, Some(MsaaMode::X4));
        assert_eq!(game_video.vi_deblur, Some(false));
        assert_eq!(game_video.crt, Some(CrtMode::ApertureGrille));
        assert_eq!(game_video.integer_scale, Some(true));
        assert_eq!(game_video.hdr, Some(HdrMode::Off));
        assert_eq!(game_video.remaster_lighting, Some(RemasterLightingMode::Off));
        assert_eq!(game_video.frame_rate, Some(FrameRateTarget::Hz120));

        let printed = knobs.to_toml();
        assert!(printed.contains("msaa = \"4x\""), "{printed}");
        assert!(printed.contains("vi-deblur = false"), "{printed}");
        assert!(printed.contains("crt = \"scanlines\""), "{printed}");
        assert!(printed.contains("integer-scale = true"), "{printed}");
        assert!(printed.contains("hdr = \"auto\""), "{printed}");
        assert!(
            printed.contains("remaster-lighting = \"subtle\""),
            "{printed}"
        );
        assert!(printed.contains("frame-rate = \"60hz\""), "{printed}");
        let reparsed: FileConfig = toml::from_str(&printed).unwrap();
        let roundtrip = Knobs::resolve(Cli::parse_from(["fn64"]), Some(reparsed), |_| None);
        assert_eq!(roundtrip.video_for_game(&sha), game_video);

        // Studio Monitor CRT parses cleanly from both CLI and fn64.toml.
        let cli_studio = Knobs::resolve(
            Cli::parse_from(["fn64", "--crt", "studio-monitor"]),
            None,
            |_| None,
        );
        assert_eq!(cli_studio.video.crt, Some(CrtMode::StudioMonitor));
        let printed_studio = cli_studio.to_toml();
        assert!(
            printed_studio.contains("crt = \"studio-monitor\""),
            "{printed_studio}"
        );
        let file_studio: FileConfig = toml::from_str(&printed_studio).unwrap();
        let roundtrip_studio =
            Knobs::resolve(Cli::parse_from(["fn64"]), Some(file_studio), |_| None);
        assert_eq!(roundtrip_studio.video.crt, Some(CrtMode::StudioMonitor));

        // CLI flag `--remaster-lighting subtle` overrides per-game `off`.
        let file2: FileConfig = toml::from_str(&toml_src).unwrap();
        let cli_knobs = Knobs::resolve(
            Cli::parse_from(["fn64", "--remaster-lighting", "subtle"]),
            Some(file2),
            |_| None,
        );
        assert_eq!(
            cli_knobs.video_for_game(&sha).remaster_lighting,
            Some(RemasterLightingMode::Subtle)
        );
    }

    #[test]
    fn crop_cli_overrides_file_and_round_trips_print_config() {
        for mode in fn64_ui::settings::SoloScreenCrop::ALL {
            let file =
                toml::from_str("[video]\nsolo-screen-crop = 'p3'\ncrop-inset-px = 1").unwrap();
            let knobs = Knobs::resolve(
                Cli::parse_from([
                    "fn64",
                    "--solo-screen-crop",
                    mode.key(),
                    "--crop-inset-px",
                    "2",
                ]),
                Some(file),
                |_| None,
            );
            let printed: FileConfig = toml::from_str(&knobs.to_toml()).unwrap();
            assert_eq!(printed.video.solo_screen_crop, Some(mode));
            assert_eq!(printed.video.crop_inset_px, Some(2));
        }
        assert!(Cli::try_parse_from(["fn64", "--solo-screen-crop", "p5"]).is_err());
    }

    #[test]
    fn instant_replay_is_opt_in_and_cli_wins() {
        let defaults = Knobs::resolve(Cli::parse_from(["fn64"]), None, |_| None);
        assert!(defaults.to_toml().contains("instant-replay = false"));
        let file = toml::from_str("[video]\ninstant-replay = false").unwrap();
        let enabled = Knobs::resolve(
            Cli::parse_from(["fn64", "--instant-replay"]),
            Some(file),
            |_| None,
        );
        let printed: FileConfig = toml::from_str(&enabled.to_toml()).unwrap();
        assert_eq!(printed.video.instant_replay, Some(true));
    }

    #[test]
    fn input_overlay_knob_resolves_cli_over_file_and_round_trips_print_config() {
        let file: FileConfig = toml::from_str("[video]\ninput-overlay = false\n").unwrap();
        let from_file = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert_eq!(from_file.video.input_overlay, Some(false));
        assert!(from_file.to_toml().contains("input-overlay = false"));

        let file: FileConfig = toml::from_str("[video]\ninput-overlay = false\n").unwrap();
        let from_cli = Knobs::resolve(
            Cli::parse_from(["fn64", "--input-overlay", "true"]),
            Some(file),
            |_| None,
        );
        assert_eq!(from_cli.video.input_overlay, Some(true));
        let printed = from_cli.to_toml();
        assert!(printed.contains("input-overlay = true"), "{printed}");
        let reparsed: FileConfig = toml::from_str(&printed).unwrap();
        let roundtrip = Knobs::resolve(Cli::parse_from(["fn64"]), Some(reparsed), |_| None);
        assert_eq!(roundtrip.video.input_overlay, Some(true));
    }

    #[test]
    fn print_build_info_flag_parses_and_emits_expected_json_shape() {
        let knobs = Knobs::resolve(
            Cli::parse_from(["fn64", "--print-build-info"]),
            None,
            |_| None,
        );
        assert!(knobs.print_build_info);

        let parsed: serde_json::Value =
            serde_json::from_str(&build_info_json()).expect("valid JSON");
        assert_eq!(parsed["version"], env!("CARGO_PKG_VERSION"));
        assert!(parsed["engine_revision"].is_null() || parsed["engine_revision"].is_string());
        if let Some(manifest) = &crate::title::LINKED_TITLE_MANIFEST {
            assert_eq!(parsed["linked_title"], manifest.title);
        } else {
            assert!(parsed["linked_title"].is_null());
        }
        let features = parsed["features"]
            .as_array()
            .expect("features must be a JSON array");
        if cfg!(feature = "runtime-rom") {
            assert!(features.iter().any(|v| v == "runtime-rom"));
        }
    }

    #[test]
    fn patch_flag_resolves_cli_over_toml_without_env_vars_and_enforces_conflicts() {
        let file: FileConfig = toml::from_str("rom = \"base.z64\"\npatch = \"from-file.bps\"\n").unwrap();
        let from_file = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |name| {
            assert!(
                !name.contains("PATCH"),
                "patch option must not read any FN64_* env var (saw {name})"
            );
            None
        });
        assert_eq!(from_file.patch, Some(PathBuf::from("from-file.bps")));
        assert_eq!(from_file.check_launch_mode(), Ok(()));

        let printed = from_file.to_toml();
        assert!(printed.contains("patch = \"from-file.bps\""), "{printed}");
        let reparsed: FileConfig = toml::from_str(&printed).unwrap();
        let roundtrip = Knobs::resolve(Cli::parse_from(["fn64"]), Some(reparsed), |_| None);
        assert_eq!(roundtrip.patch, Some(PathBuf::from("from-file.bps")));

        let file: FileConfig = toml::from_str("rom = \"base.z64\"\npatch = \"from-file.bps\"\n").unwrap();
        let from_cli = Knobs::resolve(
            Cli::parse_from(["fn64", "--patch", "from-cli.ips"]),
            Some(file),
            |_| None,
        );
        assert_eq!(from_cli.patch, Some(PathBuf::from("from-cli.ips")));

        // `--patch` without `--rom` is rejected loudly.
        let orphan = Knobs::resolve(
            Cli::parse_from(["fn64", "--patch", "only.bps"]),
            None,
            |_| None,
        );
        assert_eq!(orphan.check_launch_mode(), Err(LaunchConflict::PatchWithoutRom));

        // `--patch` with netplay is explicitly refused until M2 online patch identities.
        let netplay_toml = "\
rom = \"base.z64\"
patch = \"mod.bps\"
[netplay]
role = \"host\"
bind = \"127.0.0.1:7000\"
peer = \"127.0.0.1:7001\"
session = \"0123456789abcdef0123456789abcdef\"
";
        let netplay_file: FileConfig = toml::from_str(netplay_toml).unwrap();
        let netplay_knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(netplay_file), |_| None);
        assert_eq!(
            netplay_knobs.check_launch_mode(),
            Err(LaunchConflict::NetplayWith("--patch"))
        );

        // `--patch` allows `--finish-native-build` and `--trial-start` for
        // native AOT compilation, while still refusing `--demo`.
        let finish_knobs = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--rom",
                "base.z64",
                "--patch",
                "mod.bps",
                "--finish-native-build",
            ]),
            None,
            |_| None,
        );
        assert_eq!(finish_knobs.check_launch_mode(), Ok(()));
        let trial_knobs = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--rom",
                "base.z64",
                "--patch",
                "mod.bps",
                "--trial-start",
                "--profile-dir",
                "/tmp/p",
            ]),
            None,
            |_| None,
        );
        assert_eq!(trial_knobs.check_launch_mode(), Ok(()));
        let demo_knobs = Knobs::resolve(
            Cli::parse_from(["fn64", "--rom", "base.z64", "--patch", "mod.bps", "--demo"]),
            None,
            |_| None,
        );
        assert_eq!(
            demo_knobs.check_launch_mode(),
            Err(LaunchConflict::PatchWith("--demo"))
        );
    }

    #[test]
    fn configured_toml_patch_does_not_leak_onto_switched_or_no_patch_launches() {
        // 1. `fn64.toml` with only `patch = ...` (no `rom`): `--no-patch` suppresses it.
        let patch_only: FileConfig = toml::from_str("patch = \"title-a.ips\"\n").unwrap();
        let switched_argv = crate::relaunch::build_unpatched_home_argv(
            &[
                std::ffi::OsString::from("fn64"),
                std::ffi::OsString::from("--rom"),
                std::ffi::OsString::from("title-a.z64"),
                std::ffi::OsString::from("--patch"),
                std::ffi::OsString::from("title-a.ips"),
            ],
            Path::new("title-b.z64"),
            crate::relaunch::StartedBy::Player,
            true,
        );
        let switched = Knobs::resolve(Cli::parse_from(&switched_argv), Some(patch_only), |_| None);
        assert_eq!(switched.rom, Some(PathBuf::from("title-b.z64")));
        assert_eq!(
            switched.patch, None,
            "switching to another ROM must not inherit `patch` from fn64.toml"
        );

        // 2. `fn64.toml` pairing `rom = "title-a.z64"` + `patch = "title-a.ips"`:
        //    passing a different `--rom title-b.z64` drops `file.patch`, while
        //    passing the same `--rom title-a.z64` preserves it.
        let paired_toml = "rom = \"title-a.z64\"\npatch = \"title-a.ips\"\n";
        let same_rom = Knobs::resolve(
            Cli::parse_from(["fn64", "--rom", "title-a.z64"]),
            Some(toml::from_str(paired_toml).unwrap()),
            |_| None,
        );
        assert_eq!(same_rom.patch, Some(PathBuf::from("title-a.ips")));

        let other_rom = Knobs::resolve(
            Cli::parse_from(["fn64", "--rom", "title-b.z64"]),
            Some(toml::from_str(paired_toml).unwrap()),
            |_| None,
        );
        assert_eq!(other_rom.rom, Some(PathBuf::from("title-b.z64")));
        assert_eq!(
            other_rom.patch, None,
            "overriding configured `rom` with a different `--rom` must drop `fn64.toml` `patch`"
        );

        // Explicit `--no-patch` even suppresses `file.patch` for the same ROM.
        let explicit_unpatched = Knobs::resolve(
            Cli::parse_from(["fn64", "--rom", "title-a.z64", "--no-patch"]),
            Some(toml::from_str(paired_toml).unwrap()),
            |_| None,
        );
        assert_eq!(explicit_unpatched.patch, None);

        // `--no-patch` conflicts with `--patch` at CLI parse time.
        assert!(
            Cli::try_parse_from(["fn64", "--rom", "a.z64", "--patch", "a.bps", "--no-patch"])
                .is_err()
        );
    }

    #[test]
    fn memory_rules_resolves_cli_over_toml_round_trips_and_refuses_netplay() {
        let file: FileConfig = toml::from_str("memory-rules = \"/tmp/from-toml.gs\"\n").unwrap();
        let from_file = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert_eq!(
            from_file.memory_rules.as_deref(),
            Some(Path::new("/tmp/from-toml.gs"))
        );
        let printed = from_file.to_toml();
        assert!(printed.contains("memory-rules = \"/tmp/from-toml.gs\""), "{printed}");
        let reparsed: FileConfig = toml::from_str(&printed).unwrap();
        let roundtrip = Knobs::resolve(Cli::parse_from(["fn64"]), Some(reparsed), |_| None);
        assert_eq!(roundtrip.memory_rules, from_file.memory_rules);

        let file: FileConfig = toml::from_str("memory-rules = \"/tmp/from-toml.gs\"\n").unwrap();
        let from_cli = Knobs::resolve(
            Cli::parse_from(["fn64", "--memory-rules", "/tmp/from-cli.toml"]),
            Some(file),
            |_| None,
        );
        assert_eq!(
            from_cli.memory_rules.as_deref(),
            Some(Path::new("/tmp/from-cli.toml"))
        );

        // Netplay + memory rules must fail closed
        let netplay_conflict = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--memory-rules",
                "/tmp/rules.gs",
                "--netplay-role",
                "host",
                "--netplay-bind",
                "127.0.0.1:7000",
                "--netplay-peer",
                "127.0.0.1:7001",
                "--netplay-session",
                "0123456789abcdef0123456789abcdef",
            ]),
            None,
            |_| None,
        );
        assert_eq!(
            netplay_conflict.check_launch_mode(),
            Err(LaunchConflict::NetplayWith("--memory-rules"))
        );

        // Demo + memory rules must fail closed
        let demo_conflict = Knobs::resolve(
            Cli::parse_from(["fn64", "--memory-rules", "/tmp/rules.gs", "--demo"]),
            None,
            |_| None,
        );
        assert_eq!(
            demo_conflict.check_launch_mode(),
            Err(LaunchConflict::MemoryRulesWith("--demo"))
        );

        // `--no-memory-rules` suppresses `fn64.toml` `memory-rules`
        let file: FileConfig = toml::from_str("memory-rules = \"/tmp/from-toml.gs\"\n").unwrap();
        let suppressed = Knobs::resolve(
            Cli::parse_from(["fn64", "--no-memory-rules"]),
            Some(file),
            |_| None,
        );
        assert_eq!(suppressed.memory_rules, None);

        // `--no-memory-rules` conflicts with `--memory-rules`
        assert!(Cli::try_parse_from([
            "fn64",
            "--no-memory-rules",
            "--memory-rules",
            "/tmp/rules.gs",
        ])
        .is_err());

        // CLI `--rom` overriding a different `file.rom` drops `file.memory_rules`
        let file_for_a: FileConfig = toml::from_str(
            "rom = \"/roms/game-a.z64\"\nmemory-rules = \"/rules/game-a.gs\"\n",
        )
        .unwrap();
        let switched_rom = Knobs::resolve(
            Cli::parse_from(["fn64", "--rom", "/roms/game-b.z64"]),
            Some(file_for_a),
            |_| None,
        );
        assert_eq!(switched_rom.rom.as_deref(), Some(Path::new("/roms/game-b.z64")));
        assert_eq!(switched_rom.memory_rules, None);

        // Same ROM keeps `file.memory_rules`, and explicit CLI `--memory-rules` still wins
        let file_same: FileConfig = toml::from_str(
            "rom = \"/roms/game-a.z64\"\nmemory-rules = \"/rules/game-a.gs\"\n",
        )
        .unwrap();
        let same_rom = Knobs::resolve(
            Cli::parse_from(["fn64", "--rom", "/roms/game-a.z64"]),
            Some(file_same),
            |_| None,
        );
        assert_eq!(
            same_rom.memory_rules.as_deref(),
            Some(Path::new("/rules/game-a.gs"))
        );

        let file_override: FileConfig = toml::from_str(
            "rom = \"/roms/game-a.z64\"\nmemory-rules = \"/rules/game-a.gs\"\n",
        )
        .unwrap();
        let explicit_for_b = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--rom",
                "/roms/game-b.z64",
                "--memory-rules",
                "/rules/game-b.gs",
            ]),
            Some(file_override),
            |_| None,
        );
        assert_eq!(
            explicit_for_b.memory_rules.as_deref(),
            Some(Path::new("/rules/game-b.gs"))
        );
    }

    #[test]
    fn cli_toml_precedence_for_auto_render_scale_latency_preset_and_present_mode() {
        let toml_text = r#"
[audio]
latency-preset = "low"

[video]
render-scale = "auto"
present-mode = "mailbox"
"#;
        let file: FileConfig = toml::from_str(toml_text).expect("valid fn64.toml");
        let from_toml = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert_eq!(from_toml.video.render_scale, Some(RenderResolution::Auto));
        assert_eq!(from_toml.audio.latency_preset, Some(LatencyPreset::Low));
        assert_eq!(
            from_toml.video.present_mode,
            Some(PresentModePreference::Mailbox)
        );
        let rendered = from_toml.to_toml();
        assert!(rendered.contains("render-scale = \"auto\""), "{rendered}");
        assert!(rendered.contains("latency-preset = \"low\""), "{rendered}");
        assert!(rendered.contains("present-mode = \"mailbox\""), "{rendered}");

        // CLI beats TOML cleanly, and own-profile config only propagates CLI overrides.
        let file2: FileConfig = toml::from_str(toml_text).unwrap();
        let mut from_cli = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--render-scale",
                "2x",
                "--latency-preset",
                "safe",
                "--present-mode",
                "fifo",
            ]),
            Some(file2),
            |_| None,
        );
        assert_eq!(from_cli.video.render_scale, Some(RenderResolution::Double));
        assert_eq!(from_cli.audio.latency_preset, Some(LatencyPreset::Safe));
        assert_eq!(
            from_cli.video.present_mode,
            Some(PresentModePreference::Fifo)
        );
        let profile = PathBuf::from("/tmp/fn64-profile-test");
        from_cli.config_source_path = Some(profile.join("fn64.toml"));
        let audio_ov = from_cli.session_audio_overrides(Some(&profile));
        assert_eq!(audio_ov.latency_preset, Some(LatencyPreset::Safe));
    }

    #[test]
    fn mod_profile_cli_toml_precedence_suppression_and_mode_exclusions() {
        // TOML `mod-profile` + `rom` resolves cleanly and renders in `to_toml()`.
        let file: FileConfig = toml::from_str(
            "rom = \"/roms/base.z64\"\nmod-profile = \"/mods/profile.toml\"\n",
        )
        .unwrap();
        let from_file = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert_eq!(
            from_file.mod_profile.as_deref(),
            Some(Path::new("/mods/profile.toml"))
        );
        assert!(from_file.is_offline_mod_isolated());
        assert_eq!(from_file.check_launch_mode(), Ok(()));
        assert!(from_file
            .to_toml()
            .contains("mod-profile = \"/mods/profile.toml\""));

        // `--no-mod-profile` suppresses `fn64.toml` `mod-profile`.
        let file_sup: FileConfig = toml::from_str(
            "rom = \"/roms/base.z64\"\nmod-profile = \"/mods/profile.toml\"\n",
        )
        .unwrap();
        let suppressed = Knobs::resolve(
            Cli::parse_from(["fn64", "--no-mod-profile"]),
            Some(file_sup),
            |_| None,
        );
        assert_eq!(suppressed.mod_profile, None);
        assert!(!suppressed.is_offline_mod_isolated());

        // Switching `--rom` drops inherited `file.mod_profile`.
        let file_sw: FileConfig = toml::from_str(
            "rom = \"/roms/a.z64\"\nmod-profile = \"/mods/a.toml\"\n",
        )
        .unwrap();
        let switched = Knobs::resolve(
            Cli::parse_from(["fn64", "--rom", "/roms/b.z64"]),
            Some(file_sw),
            |_| None,
        );
        assert_eq!(switched.mod_profile, None);

        // Explicit CLI `--mod-profile` suppresses inherited `file.patch` and `file.memory_rules`.
        let file_inherited: FileConfig = toml::from_str(
            "rom = \"/roms/a.z64\"\npatch = \"/p/a.bps\"\nmemory-rules = \"/r/a.gs\"\n",
        )
        .unwrap();
        let explicit_profile = Knobs::resolve(
            Cli::parse_from(["fn64", "--mod-profile", "/mods/a.toml"]),
            Some(file_inherited),
            |_| None,
        );
        assert_eq!(
            explicit_profile.mod_profile.as_deref(),
            Some(Path::new("/mods/a.toml"))
        );
        assert_eq!(explicit_profile.patch, None);
        assert_eq!(explicit_profile.memory_rules, None);
        assert_eq!(explicit_profile.check_launch_mode(), Ok(()));

        // Competing configured positives in `fn64.toml` fail closed.
        let competing_file: FileConfig = toml::from_str(
            "rom = \"/roms/a.z64\"\nmod-profile = \"/mods/a.toml\"\npatch = \"/p/a.bps\"\n",
        )
        .unwrap();
        let competing = Knobs::resolve(Cli::parse_from(["fn64"]), Some(competing_file), |_| None);
        assert_eq!(
            competing.check_launch_mode(),
            Err(LaunchConflict::ModProfileWith("--patch"))
        );

        // `--mod-profile` without `--rom` fails closed.
        let no_rom = Knobs::resolve(
            Cli::parse_from(["fn64", "--mod-profile", "/mods/a.toml"]),
            None,
            |_| None,
        );
        assert_eq!(no_rom.check_launch_mode(), Err(LaunchConflict::ModProfileWithoutRom));

        // `--approved-mod-receipt` without `--mod-profile` fails closed.
        let orphan_receipt = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--rom",
                "/roms/a.z64",
                "--approved-mod-receipt",
                &"a".repeat(64),
            ]),
            None,
            |_| None,
        );
        assert_eq!(
            orphan_receipt.check_launch_mode(),
            Err(LaunchConflict::ApprovedModReceiptWithoutProfile)
        );

        // Offline/mode exclusions: netplay, demo, patch, memory-rules; native
        // AOT lifecycle flags (`--finish-native-build`, `--trial-start`) and
        // Quick Launch are allowed for mod profiles.
        let netplay_conflict = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--rom",
                "/roms/a.z64",
                "--mod-profile",
                "/mods/a.toml",
                "--netplay-role",
                "host",
                "--netplay-bind",
                "127.0.0.1:7000",
                "--netplay-peer",
                "127.0.0.1:7001",
                "--netplay-session",
                "0123456789abcdef0123456789abcdef",
            ]),
            None,
            |_| None,
        );
        assert_eq!(
            netplay_conflict.check_launch_mode(),
            Err(LaunchConflict::ModProfileWith("--netplay-*"))
        );

        let demo_k = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--rom",
                "/roms/a.z64",
                "--profile-dir",
                "/tmp/p",
                "--mod-profile",
                "/m.toml",
                "--demo",
            ]),
            None,
            |_| None,
        );
        assert_eq!(
            demo_k.check_launch_mode(),
            Err(LaunchConflict::ModProfileWith("--demo"))
        );

        for flag in ["--finish-native-build", "--trial-start"] {
            let k = Knobs::resolve(
                Cli::parse_from([
                    "fn64",
                    "--rom",
                    "/roms/a.z64",
                    "--profile-dir",
                    "/tmp/p",
                    "--mod-profile",
                    "/m.toml",
                    flag,
                ]),
                None,
                |_| None,
            );
            assert_eq!(k.check_launch_mode(), Ok(()), "{flag}");
        }

        // Quick Launch is allowed for both `--patch` and `--mod-profile`.
        for extra in [
            &["--patch", "/p/a.bps"][..],
            &["--mod-profile", "/mods/a.toml"][..],
        ] {
            let k = Knobs::resolve(
                Cli::parse_from(
                    [
                        "fn64",
                        "--rom",
                        "/roms/a.z64",
                        "--players-game",
                        "--home-action",
                        "quick-launch",
                    ]
                    .into_iter()
                    .chain(extra.iter().copied()),
                ),
                None,
                |_| None,
            );
            assert!(k.quick_launch_allowed(), "{extra:?}");
        }
    }

    #[test]
    fn motion_interpolation_cli_and_per_game_precedence_and_120hz_does_not_enable() {
        // `--frame-rate 120hz` alone NEVER silently enables motion interpolation.
        let hz120_only = Knobs::resolve(
            Cli::parse_from(["fn64", "--frame-rate", "120hz"]),
            None,
            |_| None,
        );
        assert_eq!(
            hz120_only.video.frame_rate,
            Some(crate::video_config::FrameRateTarget::Hz120)
        );
        assert_eq!(hz120_only.video.motion_interpolation, None);

        // Precedence: CLI > [game.<sha>] > [video].
        let sha = "a".repeat(64);
        let toml_text = format!(
            "[video]\nframe-rate = \"120hz\"\nmotion-interpolation = \"off\"\n\
             [game.\"{sha}\"]\nmotion-interpolation = \"guarded-3d\"\n"
        );
        let file: FileConfig = toml::from_str(&toml_text).expect("parse fn64.toml");
        let from_file = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert_eq!(
            from_file.video.motion_interpolation,
            Some(crate::video_config::MotionInterpolation::Off)
        );
        assert_eq!(
            from_file.video_for_game(&sha).motion_interpolation,
            Some(crate::video_config::MotionInterpolation::Guarded3d)
        );

        let file2: FileConfig = toml::from_str(&toml_text).expect("parse fn64.toml");
        let cli_wins = Knobs::resolve(
            Cli::parse_from(["fn64", "--motion-interpolation", "off"]),
            Some(file2),
            |_| None,
        );
        assert_eq!(
            cli_wins.video_for_game(&sha).motion_interpolation,
            Some(crate::video_config::MotionInterpolation::Off)
        );
    }

    #[test]
    fn widescreen_mode_cli_flag_and_toml_precedence() {
        for (arg, expected) in [
            ("classic", WidescreenMode::Classic),
            ("16:9", WidescreenMode::Wide16x9),
            ("21:9", WidescreenMode::Ultra21x9),
        ] {
            let resolved = Knobs::resolve(
                Cli::parse_from(["fn64", "--widescreen-mode", arg]),
                None,
                |_| None,
            );
            assert_eq!(resolved.video.widescreen_mode, Some(expected));
            assert_eq!(resolved.video_cli_overrides.widescreen_mode, Some(expected));
        }

        let sha = "b".repeat(64);
        let toml_text = format!(
            "[video]\nwidescreen-mode = \"16:9\"\n\
             [game.\"{sha}\"]\nwidescreen-mode = \"21:9\"\n"
        );
        let file: FileConfig = toml::from_str(&toml_text).expect("parse fn64.toml");
        let from_file = Knobs::resolve(Cli::parse_from(["fn64"]), Some(file), |_| None);
        assert_eq!(from_file.video.widescreen_mode, Some(WidescreenMode::Wide16x9));
        assert_eq!(
            from_file.video_for_game(&sha).widescreen_mode,
            Some(WidescreenMode::Ultra21x9)
        );

        let file2: FileConfig = toml::from_str(&toml_text).expect("parse fn64.toml");
        let cli_wins = Knobs::resolve(
            Cli::parse_from(["fn64", "--widescreen-mode", "classic"]),
            Some(file2),
            |_| None,
        );
        assert_eq!(
            cli_wins.video_for_game(&sha).widescreen_mode,
            Some(WidescreenMode::Classic)
        );
    }

    #[test]
    fn can_return_to_home_allows_home_and_cli_solo_and_blocks_standalone_or_scripted() {
        let resolve = |args: &[&str]| Knobs::resolve(Cli::parse_from(args), None, |_| None);

        // Solo game launched from Home or CLI `--rom` can return to Library.
        assert!(resolve(&["fn64", "--rom", "a.z64", "--players-game"]).can_return_to_home());
        assert!(resolve(&["fn64", "--rom", "a.z64"]).can_return_to_home());

        // Standalone, demo, online room/netplay, and scripted launches cannot.
        assert!(!resolve(&["fn64", "--rom", "a.z64", "--standalone"]).can_return_to_home());
        assert!(!resolve(&["fn64", "--demo"]).can_return_to_home());
        let mut with_room_link = resolve(&["fn64", "--rom", "a.z64"]);
        with_room_link.room_link = Some("127.0.0.1:9000".parse().expect("socket addr"));
        assert!(!with_room_link.can_return_to_home());
        let session = "0123456789abcdef0123456789abcdef";
        assert!(!resolve(&[
            "fn64",
            "--rom",
            "a.z64",
            "--room-link",
            "127.0.0.1:9000",
            "--netplay-role",
            "host",
            "--netplay-bind",
            "127.0.0.1:7000",
            "--netplay-peer",
            "127.0.0.1:7001",
            "--netplay-session",
            session,
        ])
        .can_return_to_home());
        assert!(!resolve(&[
            "fn64",
            "--rom",
            "a.z64",
            "--frame-dump",
            "/tmp/out.png"
        ])
        .can_return_to_home());
    }

    #[test]
    fn realistic_legacy_config_with_all_13_keys_and_deprecated_keys_loads_and_saves_cleanly() {
        let sha = "a".repeat(64);
        let toml_text = format!(
            r#"
quick-launch = true
legacy-top-level-key = "old-value"

[audio]
volume = 0.75
muted = false
latency-preset = "safe"
removed-audio-buffer-ms = 42

[video]
hud = true
overscan = 4
anisotropic-filtering = "16x"
color-32bit = "on"
crop-inset-px = 0
geometry-precision = "standard"
instant-replay = false
motion-interpolation = "guarded-3d"
present-mode = "auto"
remaster-lighting = "subtle"
solo-screen-crop = "off"
texture-filter = "authentic"
ui-scale = "couch"
widescreen-mode = "classic"
deprecated-video-knob = "legacy"

[input]
deadzone = 0.2

[input.keyboard]
a = "KeyZ"

[game."{sha}"]
camera = "widescreen"
render-scale = "2x"
title = "Custom Title"
future-per-game-flag = true

[game."{sha}".settings]
custom-title-knob = "enabled"
"#
        );

        let parsed = parse_file_config(&toml_text).expect("legacy fn64.toml must parse cleanly");
        assert_eq!(
            parsed.ignored_keys,
            vec![
                "audio.removed-audio-buffer-ms".to_owned(),
                format!("game.{sha}.future-per-game-flag"),
                "legacy-top-level-key".to_owned(),
                "video.deprecated-video-knob".to_owned(),
            ],
            "only truly unknown keys should be reported; [input] and [game.<sha>.settings] are valid"
        );
        let warning = format_ignored_keys_warning(Path::new("fn64.toml"), &parsed.ignored_keys);
        assert!(warning.contains("audio.removed-audio-buffer-ms"), "{warning}");
        assert!(warning.contains("video.deprecated-video-knob"), "{warning}");

        let knobs = Knobs::resolve(Cli::parse_from(["fn64"]), Some(parsed.config), |_| None);
        assert_eq!(knobs.quick_launch, Some(true));
        assert_eq!(knobs.audio.volume_milli, Some(750));
        assert_eq!(knobs.audio.muted, Some(false));
        assert_eq!(knobs.audio.latency_preset, Some(LatencyPreset::Safe));
        assert_eq!(knobs.video.hud, Some(true));
        assert_eq!(knobs.video.overscan, Some(4));
        assert_eq!(
            knobs.video.anisotropic_filtering,
            Some(AnisotropicFiltering::X16)
        );
        assert_eq!(knobs.video.color_32bit, Some(Color32BitMode::On));
        assert_eq!(knobs.video.crop_inset_px, Some(0));
        assert_eq!(
            knobs.video.geometry_precision,
            Some(GeometryPrecision::Standard)
        );
        assert_eq!(knobs.video.instant_replay, Some(false));
        assert_eq!(
            knobs.video.motion_interpolation,
            Some(MotionInterpolation::Guarded3d)
        );
        assert_eq!(knobs.video.present_mode, Some(PresentModePreference::Auto));
        assert_eq!(
            knobs.video.remaster_lighting,
            Some(RemasterLightingMode::Subtle)
        );
        assert_eq!(
            knobs.video.solo_screen_crop,
            Some(fn64_ui::settings::SoloScreenCrop::Off)
        );
        assert_eq!(
            knobs.video.texture_filter,
            Some(TextureFilterMode::Authentic)
        );
        assert_eq!(knobs.video.ui_scale, Some(fn64_ui::couch::UiScaleMode::Couch));
        assert_eq!(knobs.video.widescreen_mode, Some(WidescreenMode::Classic));
        assert_eq!(knobs.video_for_game(&sha).camera, Some(CameraAspect::Widescreen));
        assert_eq!(
            knobs.video_for_game(&sha).render_scale,
            Some(RenderResolution::Double)
        );

        // Saving from GUI settings preserves valid settings and remains parseable.
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("fn64.toml");
        std::fs::write(&cfg_path, &toml_text).expect("write");

        let mut video = crate::video_config::VideoConfig::load_in(Some(dir.path()), None);
        assert_eq!(video.overscan, 4);
        assert_eq!(video.anisotropic_filtering, AnisotropicFiltering::X16);
        video.set_overscan(6);
        video.save();

        let mut audio = crate::audio_config::AudioConfig::load_in(Some(dir.path()));
        assert!((audio.master_volume - 0.75).abs() < 1e-6);
        assert_eq!(audio.latency_preset, LatencyPreset::Safe);
        audio.muted = true;
        audio.save();

        let reloaded_text = std::fs::read_to_string(&cfg_path).expect("read saved fn64.toml");
        let reloaded = parse_file_config(&reloaded_text).expect("saved fn64.toml still parses");
        assert_eq!(reloaded.config.quick_launch, Some(true));
        assert_eq!(reloaded.config.video.overscan, Some(6));
        assert_eq!(reloaded.config.audio.muted, Some(true));
        assert_eq!(
            reloaded.config.game.get(&sha).and_then(|g| g.title.as_deref()),
            Some("Custom Title")
        );
        assert!(reloaded.config.input.is_some());
    }

    #[test]
    fn unknown_future_keys_in_all_sections_load_cleanly_without_panic() {
        let sha = "b".repeat(64);
        let toml_text = format!(
            r#"
future-root = 123
render = "wgpu"

[future-table]
nested = true

[audio]
volume = 0.5
future-audio = "spatial"

[video]
overscan = 2
future-video = {{ sub = 1 }}

[boot]
resident-sections = 2
future-boot = true

[diagnostics]
demo-frames = 10
future-diag = "trace"

[debug]
ui = true
future-debug = 9

[native]
automatic = false
future-native = "turbo"

[wgpu]
gpu-triangle-draw = true
future-wgpu = "vk"

[netplay]
relay-url = "wss://relay.example"
future-netplay = 7

[game."{sha}"]
overscan = 5
future-game = "extra"
"#
        );

        let parsed = parse_file_config(&toml_text).expect("future keys must parse cleanly");
        assert_eq!(parsed.config.render, Some(RenderBackendKind::Wgpu));
        assert_eq!(parsed.config.audio.volume, Some(0.5));
        assert_eq!(parsed.config.video.overscan, Some(2));
        assert_eq!(parsed.config.boot.resident_sections, Some(2));
        assert_eq!(parsed.config.diagnostics.demo_frames, Some(10));
        assert_eq!(parsed.config.debug.ui, Some(true));
        assert_eq!(parsed.config.native.automatic, Some(false));
        assert_eq!(parsed.config.wgpu.gpu_triangle_draw, Some(true));
        assert_eq!(
            parsed
                .config
                .netplay
                .as_ref()
                .and_then(|n| n.relay_url.as_deref()),
            Some("wss://relay.example")
        );
        assert_eq!(
            parsed.config.game.get(&sha).and_then(|g| g.overscan),
            Some(5)
        );
        assert_eq!(
            parsed.ignored_keys,
            vec![
                "audio.future-audio".to_owned(),
                "boot.future-boot".to_owned(),
                "debug.future-debug".to_owned(),
                "diagnostics.future-diag".to_owned(),
                "future-root".to_owned(),
                "future-table".to_owned(),
                format!("game.{sha}.future-game"),
                "native.future-native".to_owned(),
                "netplay.future-netplay".to_owned(),
                "video.future-video".to_owned(),
                "wgpu.future-wgpu".to_owned(),
            ]
        );
    }

    #[test]
    fn malformed_default_config_never_panics_and_gui_saves_never_clobber_it() {
        for (label, bad_content) in [
            ("syntax error", "render = [not valid toml\n"),
            ("invalid enum", "[video]\noverscan = 8\ncamera = \"stretch\"\n"),
        ] {
            let profile = tempfile::tempdir().expect("tempdir");
            let cfg_dir = profile.path().join("config");
            std::fs::create_dir_all(&cfg_dir).expect("mkdir");
            let cfg_path = cfg_dir.join("fn64.toml");
            std::fs::write(&cfg_path, bad_content).expect("write");

            let loaded = load_file_config_with_profile(None, Some(profile.path()), None);
            assert!(
                loaded.is_none(),
                "{label}: malformed default fn64.toml must fall back to None"
            );

            // GUI video/audio/native saves must refuse to overwrite the malformed file.
            let mut video = crate::video_config::VideoConfig::load_in(Some(&cfg_dir), None);
            video.set_overscan(3);
            video.save();

            let mut audio = crate::audio_config::AudioConfig::load_in(Some(&cfg_dir));
            audio.muted = true;
            audio.save();

            assert!(
                save_automatic_native(&cfg_path, false).is_err(),
                "{label}: save_automatic_native must refuse malformed fn64.toml"
            );
            assert!(
                crate::video_config::save_game_title(Some(&cfg_dir), &"c".repeat(64), Some("X"))
                    .is_err(),
                "{label}: save_game_title must refuse malformed fn64.toml"
            );

            assert_eq!(
                std::fs::read_to_string(&cfg_path).expect("read"),
                bad_content,
                "{label}: user's unreadable fn64.toml must remain byte-for-byte untouched"
            );
        }
    }

    #[test]
    fn play_script_cli_parses_options_and_enforces_conflicts_without_breaking_existing_replays() {
        // Companion flags require --play-script.
        assert!(Cli::try_parse_from(["fn64", "--play-report", "out.json"]).is_err());
        assert!(Cli::try_parse_from(["fn64", "--fields", "60"]).is_err());
        assert!(Cli::try_parse_from(["fn64", "--play-window-start", "60"]).is_err());
        assert!(Cli::try_parse_from(["fn64", "--play-pin-fields", "60,120"]).is_err());
        // Invalid pin fields rejected at parse time.
        assert!(
            Cli::try_parse_from([
                "fn64",
                "--rom",
                "game.z64",
                "--play-script",
                "play.json",
                "--play-pin-fields",
                "0,60",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "fn64",
                "--rom",
                "game.z64",
                "--play-script",
                "play.json",
                "--play-pin-fields",
                "abc",
            ])
            .is_err()
        );

        let knobs = Knobs::resolve(
            Cli::parse_from([
                "fn64",
                "--rom",
                "game.z64",
                "--play-script",
                "play.json",
                "--play-report",
                "report.json",
                "--fields",
                "300",
                "--play-window-start",
                "60",
                "--play-pin-fields",
                "60,180,300",
                "--render-scale",
                "4x",
                "--widescreen-mode",
                "16:9",
            ]),
            Some(FileConfig {
                diagnostics: FileDiagnostics {
                    input_probe: Some("KeyA".to_owned()),
                    ..FileDiagnostics::default()
                },
                ..FileConfig::default()
            }),
            |_| None,
        );
        let ps = knobs.play_script.as_ref().expect("play_script resolved");
        assert_eq!(ps.script, PathBuf::from("play.json"));
        assert_eq!(ps.report.as_deref(), Some(Path::new("report.json")));
        assert_eq!(ps.fields, Some(300));
        assert_eq!(ps.play_window_start, Some(60));
        assert_eq!(ps.pin_fields, vec![60, 180, 300]);
        assert!(knobs.diagnostics.input_probe.is_none());
        assert!(knobs.is_scripted());
        assert!(!knobs.is_attended());
        assert!(!knobs.is_interactive_desktop_play());
        assert!(knobs.check_launch_mode().is_ok());

        // Requires --rom on unlinked builds.
        let no_rom = Knobs::resolve(
            Cli::parse_from(["fn64", "--play-script", "play.json"]),
            None,
            |_| None,
        );
        if cfg!(not(fn64_game_linked)) {
            assert_eq!(
                no_rom.check_launch_mode(),
                Err(LaunchConflict::PlayScriptWithoutRom)
            );
        }

        // Clap rejects conflicting launch modes.
        for flag in [
            "--controller-replay=pad.sched",
            "--demo",
            "--settings",
            "--print-config",
            "--print-build-info",
            "--input-probe=KeyA",
        ] {
            assert!(
                Cli::try_parse_from([
                    "fn64",
                    "--rom",
                    "game.z64",
                    "--play-script",
                    "play.json",
                    flag,
                ])
                .is_err(),
                "must reject --play-script with {flag}"
            );
        }

        // Config/env conflicts caught by check_launch_mode.
        let mut with_patch = knobs.clone();
        with_patch.patch = Some(PathBuf::from("mod.bps"));
        assert_eq!(
            with_patch.check_launch_mode(),
            Err(LaunchConflict::PlayScriptWith("--patch"))
        );

        // Existing --controller-replay and --field-replay remain intact.
        let ctrl = Knobs::resolve(
            Cli::parse_from(["fn64", "--controller-replay", "match.sched"]),
            None,
            |_| None,
        );
        assert!(ctrl.play_script.is_none());
        assert_eq!(
            ctrl.controller_replay.as_deref(),
            Some(Path::new("match.sched"))
        );
    }
}

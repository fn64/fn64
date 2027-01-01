//! Values that cross between `fn64-emu` and the window thread. None of them
//! borrows guest RDRAM or any `fn64-abi` thread-local owner.

use crate::video_config::{CameraAspect, VideoConfig};
use std::path::PathBuf;
use std::time::Instant;

/// Boot results the window needs before it can open.
pub(super) struct ReadyInfo {
    #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
    pub recording: std::sync::Weak<()>,
    pub title: String,
    /// The booted cartridge's save device, for the Couch Drawer.
    pub save_chip: String,
    /// Slot times and save/load results, shared for the session's life.
    pub save_states: crate::save_states::SaveStateBoard,
    pub icon_rgba: Vec<u8>,
    pub video: VideoConfig,
    /// Loaded host audio presentation preferences (single load from boot, with
    /// any external `--config` / shard-root overrides already applied).
    pub audio: crate::audio_config::AudioConfig,
    /// Explicit config directory when `--profile-dir` isolates per-user config.
    pub config_dir_override: Option<PathBuf>,
    /// Live title plugin + validated declarative setting store, when linked.
    pub title_settings: Option<crate::title::TitleSettingsState>,
    /// Lock-free host audio presentation controls (volume, mute, limiter,
    /// device-loss recovery count), when audio output is active.
    pub audio_controls: Option<fn64_audio::AudioPresentationControls>,
    pub active_renderer: &'static str,
    pub engine: crate::diagnostics_export::Engine,
    pub screenshot_dir: PathBuf,
    pub census_armed: bool,
    /// Every completed field must be observed (frame trip/dump, traces), so
    /// redraw suppression and nonblocking acquisition stay off.
    pub needs_every_presentation: bool,
    /// True while lockstep netplay is active: locks simulation-scoped overlay
    /// settings and disables in-place restart.
    pub netplay_active: bool,
    /// Opt-in Debug tab enabled (`--debug-ui` or `[debug] ui = true`).
    pub debug_ui_enabled: bool,
    /// Initial Debug tab telemetry, when `debug_ui_enabled` is true.
    pub debug_telemetry: Option<crate::flight_recorder::DebugUiTelemetry>,
    /// Configured netplay WebSocket relay URL (`--relay-url` / `[netplay] relay-url`).
    pub netplay_relay_url: String,
    /// True when this session runs under an active M2 mod profile: freezes
    /// profile title settings and texture pack selection until relaunch.
    pub mod_profile_pinned: bool,
}

/// What the window must stage into its presenter before rendering.
pub(super) enum Stage {
    /// Tightly packed RGBA8888 at the presented extent.
    Native {
        rgba: Vec<u8>,
        width: u32,
        height: u32,
    },
    /// The selected native or enhanced field with its window placement.
    PostVi(crate::present::field::WindowField),
    /// Keep whatever the presenter already holds.
    Keep,
}

/// Immutable pair token carried with [`FramePayload`] from verified HLE
/// scanout (before the one-field HD queue so lag never stacks).
pub(super) struct MotionPairToken {
    pub scene_epoch: fn64_render_wgpu::interpolation::SceneEpoch,
    pub samples: Vec<std::sync::Arc<fn64_render_wgpu::hle::HleViewSample>>,
    pub native_field: fn64_render::PresentedPostViField,
}

/// One prepared field. Latest wins: an unconsumed frame is replaced.
pub(super) struct FramePayload {
    pub seq: u64,
    pub stage: Stage,
    pub field_camera: CameraAspect,
    pub staged_render_scale: u32,
    /// Native VI field dimensions `(width, height)` for predicted raster and
    /// Auto display-fit scale calculations.
    pub native_source_size: (u32, u32),
    /// Optional verified HLE view sample pair sourced from the current scanout
    /// before the one-field `GeometryPlayback` queue (zero lag stacking).
    pub motion_pair: Option<MotionPairToken>,
    /// Rolling HD coverage over unique guest fields while >1× is requested.
    pub hd_coverage: Option<crate::geometry_playback::HdCoverageSnapshot>,
    /// Why this field dropped back to native 1× when a higher presentation
    /// scale was requested; `None` when native was requested or the requested
    /// scale is active.
    pub scale_fallback: Option<crate::stack::ScaleFallbackReason>,
    /// Throttled (4 Hz) VI-field timing sample computed on `fn64-emu` for the
    /// side-panel live stats readout.
    pub timing_sample: Option<crate::stack::HudSample>,
    /// The F3 HUD's live timing line, sampled on `fn64-emu`.
    pub hud_line: Option<String>,
    /// This field carries the next presentation heartbeat; the window reads
    /// back its staged image when the census asks for the stage hash.
    pub heartbeat_due: bool,
    /// `fn64-emu`'s own account of this field, opaque to the window and
    /// returned in the [`PresentReport`] of its first presentation. A
    /// superseded frame drops its record with it.
    pub record: super::PreparedRecord,
    /// Latest opt-in Debug tab telemetry, when `--debug-ui` is active.
    pub debug_telemetry: Option<crate::flight_recorder::DebugUiTelemetry>,
    /// Guest-consumed N64 controller state for the live Presentation-only
    /// input visualizer overlay, sampled on `fn64-emu` when enabled.
    pub visualizer_state: Option<fn64_ui::ControllerVisualizerState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PresentResult {
    Submitted { before_reconfigure: bool },
    Skipped,
    Failed,
}

/// The window's account of one presentation attempt.
pub(super) struct PresentReport {
    /// The payload this present showed, with its record on the first
    /// presentation; `None` for an OS redraw that re-submitted already staged
    /// content.
    pub seq: u64,
    pub record: Option<super::PreparedRecord>,
    pub started: Instant,
    pub ended: Instant,
    pub result: PresentResult,
    pub overlay_open_before: bool,
    pub overlay_open_after: bool,
    pub overlay_active_after: bool,
    #[cfg(feature = "field-costs")]
    pub costs: Option<Box<fn64_runtime::field_costs::Video>>,
    pub stage_sha256: Option<String>,
}

/// Window state that changes the emulation side's presentation decisions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct UiState {
    pub overlay_active: bool,
    pub surface_occluded: bool,
    pub window_minimized: bool,
    pub window_focused: bool,
    pub window_open: bool,
    pub occlusion_epoch: u64,
}

pub(super) enum EmuCommand {
    UserInput,
    /// The window and presenter exist and the presentation path is warm:
    /// guest/host wall time may begin.
    Start {
        worker_presentation: bool,
        gpu_backend: &'static str,
        gpu_adapter: Option<String>,
    },
    Ui(UiState),
    Video(Box<VideoConfig>),
    InvalidatePresentCache,
    SaveState {
        slot: fn64_ui::couch::StateSlot,
        thumbnail: Option<crate::save_preview::Thumbnail>,
    },
    LoadState {
        slot: fn64_ui::couch::StateSlot,
        thumbnail: Option<crate::save_preview::Thumbnail>,
    },
    SaveAuto {
        thumbnail: Option<crate::save_preview::Thumbnail>,
    },
    LoadAuto {
        thumbnail: Option<crate::save_preview::Thumbnail>,
    },
    UndoLoad {
        thumbnail: Option<crate::save_preview::Thumbnail>,
    },
    RedoLoad {
        thumbnail: Option<crate::save_preview::Thumbnail>,
    },
    /// The player wants to leave. The game ends if that loses nothing the
    /// player had not `read` about, or answers `SessionEvent::Stays`.
    Leave {
        path: &'static str,
        read: crate::leave::Read,
    },
    Presented(PresentReport),
    Debug(crate::overlay::DebugCommand),
    Shutdown {
        path: &'static str,
        exit_code: Option<i32>,
    },
}

/// Handed back after `fn64-emu` finished its ABI teardown.
pub(super) struct ExitReport {
    pub exit_code: Option<i32>,
    /// True iff this session flushed a changed non-empty `observed/plan.json`
    /// on clean exit (warranting a background `RefreshObserved` build).
    #[cfg(not(fn64_game_linked))]
    pub observed_plan_updated: bool,
    /// Recoverable guest fault that stopped the session cleanly without
    /// panicking the host process, when any occurred.
    pub guest_crash: Option<fn64_abi::GuestCrashReport>,
    /// Session-wide field timing summary for the persistent exit perf log.
    pub perf_summary: crate::runtime_log::SessionPerfSummary,
}

/// The window-owned settings of [`VideoConfig`] the emulation side reads.
/// `field_camera` is excluded: `fn64-emu` derives it per field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VideoKey {
    overscan: u32,
    zoom_fill: bool,
    widescreen_mode: crate::video_config::WidescreenMode,
    display_filter: crate::video_config::DisplayFilter,
    hud_visible: bool,
    input_overlay_visible: bool,
    game_resolution: crate::video_config::RenderResolution,
    effective_scale: crate::video_config::ResolvedScale,
    upscale_style: crate::video_config::UpscaleStyle,
    sprite_filter: crate::video_config::SpriteFilter,
    anti_aliasing: crate::video_config::AntiAliasing,
    frame_rate: crate::video_config::FrameRateTarget,
    motion_interpolation: crate::video_config::MotionInterpolation,
}

pub(super) fn video_key(video: &VideoConfig) -> VideoKey {
    VideoKey {
        overscan: video.overscan,
        zoom_fill: video.zoom_fill,
        widescreen_mode: video.effective_widescreen_mode(),
        display_filter: video.display_filter,
        hud_visible: video.hud_visible(),
        input_overlay_visible: video.input_overlay_visible(),
        game_resolution: video.game_resolution(),
        effective_scale: video.effective_scale(),
        upscale_style: video.effective_upscale_style(),
        sprite_filter: video.effective_sprite_filter(),
        anti_aliasing: video.effective_anti_aliasing(),
        frame_rate: video.effective_frame_rate(),
        motion_interpolation: video.effective_motion_interpolation(),
    }
}

impl EmuCommand {
    pub(super) fn cancels_quick_launch(&self) -> bool {
        matches!(
            self,
            Self::UserInput
                | Self::SaveState { .. }
                | Self::LoadState { .. }
                | Self::SaveAuto { .. }
                | Self::LoadAuto { .. }
                | Self::UndoLoad { .. }
                | Self::RedoLoad { .. }
        )
    }
}

#[cfg(all(test, fn64_runtime_rom))]
#[test]
fn quick_launch_never_starts_over_an_existing_timeline_or_live_input() {
    for command in [
        EmuCommand::UserInput,
        EmuCommand::LoadState {
            slot: fn64_ui::couch::StateSlot::One,
            thumbnail: None,
        },
        EmuCommand::LoadAuto { thumbnail: None },
        EmuCommand::UndoLoad { thumbnail: None },
        EmuCommand::RedoLoad { thumbnail: None },
    ] {
        let mut launch = crate::quick_launch::Launch::new(true);
        assert!(launch.pending());
        if command.cancels_quick_launch() {
            launch.cancel();
        }
        assert!(!launch.pending() && !launch.warping());
    }
}

//! Host-neutral UI crate for fn64 shells (`fn64-shell` and out-of-tree title
//! harnesses).
//!
//! ## Architecture: one-way `UiSnapshot` -> `Vec<UiCommand>`
//!
//! `fn64-ui` owns presentation state for the settings overlay, HUD, and
//! game library, but never touches disk, process-global state,
//! `fn64-abi`, `fn64-runtime`, or controller/window backends directly. Every
//! frame, the host builds an immutable [`UiSnapshot`] and calls
//! [`Overlay::run_frame`]; the UI renders widgets and returns a [`UiFrame`]
//! carrying typed [`UiCommand`]s for the host to validate, apply, and persist.
//! The [couch] module follows the same boundary for the library and in-game drawers.
//!
//! ## Why no `egui-winit`
//!
//! The overlay only needs pointer events plus basic text entry and editing
//! keys (for future room codes and direct IP fields). Keeping that translation
//! hand-rolled in [`winit_input`] avoids a second winit-version coupling while
//! keeping `fn64-ui` usable on non-winit hosts (`default-features = false`).

pub mod controls;
pub mod couch;
pub mod input_visualizer;
pub mod model;
pub mod overlay;
pub mod rom_linker;
pub mod scene_hooks;
pub mod settings;
#[cfg(feature = "winit")]
pub mod winit_input;

pub use controls::{
    BindingRowData, BuiltInPreset, ConflictMap, ControlScope, ControllerProfile, ControlsAction,
    ControlsInspectorMode, ControlsInspectorSnapshot, ControlsInspectorState, CustomPresetSummary,
    InputEditMode, OnePadScreen, PhysicalButton, PortControlsStatus,
};
pub use model::{
    apply_deadzone_f, camera_readout, geometry_readout, AntiAliasing, AudioSnapshot, BindTarget,
    CameraAspect, Capture, CaptureResolution, ControllerVisualizerState, CrtMode, DebugSnapshot,
    DisplayFilter, FrameRateCompatibility, FrameRateCompatibilityWarning, FrameRateTarget,
    GamepadNavEvent, HdrMode, HudReadout, InputSnapshot, InputVisualizerPosition,
    InputVisualizerSnapshot, MotionInterpolation, MsaaMode, N64Button, NativeMotionLimitReason,
    NetplayMode, NetplaySnapshot, NetplayStatus, RemasterLightingMode, RenderResolution,
    SpriteFilter, StickCalibration,
    StickDir, Tab, UiCommand, UiSnapshot, UpscaleStyle, VideoSnapshot, SMOOTH_3D_MOTION_DISCLOSURE,
};
pub use overlay::{Overlay, UiFrame};
pub use rom_linker::{RomLinker, RomLinkerCommand, RomLinkerFrame, RomLinkerSnapshot};
pub use scene_hooks::{
    draw_distance_setting_decl, fog_end_setting_decl, fog_start_setting_decl,
    lod_distance_setting_decl, DrawDistanceOverride, FogPlanes, LodThresholdOverride,
    SceneHookError, SceneHookScope, DRAW_DISTANCE_MAX_SCALE, DRAW_DISTANCE_MIN_SCALE,
    DRAW_DISTANCE_SETTING_KEY, FOG_END_SETTING_KEY, FOG_START_SETTING_KEY, LOD_DISTANCE_MAX_SCALE,
    LOD_DISTANCE_MIN_SCALE, LOD_DISTANCE_SETTING_KEY, N64_FOG_PLANE_MAX, N64_FOG_PLANE_MIN,
};
pub use settings::{
    simulation_settings_digest, SettingDecl, SettingDefault, SettingKind, SettingScope,
    SettingStore, SettingValidationError, SettingValue, TitleSettingEntry,
    FRAME_RATE_TARGET_SETTING, MOTION_INTERPOLATION_SETTING,
};

#[cfg(feature = "wgpu-renderer")]
pub use overlay::PreparedOverlayPaint;

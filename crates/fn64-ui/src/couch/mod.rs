//! Desktop UI with the library, online rooms,
//! `Tab` Docked Couch Drawer, and floating `F1` Quick Drawer.
//!
//! Follows the crate's one-way boundary: the host builds an immutable snapshot,
//! [`CouchUi`] renders it and returns typed [`CouchCommand`]s. The UI never
//! touches disk, network, audio, or emulator state, so a control only changes
//! appearance once the host reflects the command in its next snapshot.
//!
//! Host integration per frame:
//! 1. Feed window events to [`CouchUi::on_window_event`]; when it returns
//!    `true`, do not also forward the event to the game.
//! 2. Call [`CouchUi::run_home`] or [`CouchUi::run_game`].
//! 3. While in game, render into [`compute_game_viewport_rect`].
//! 4. Paint with [`CouchUi::prepare_gpu_frame`], `encode_gpu_frame`, and
//!    `finish_gpu_frame` (`wgpu-renderer` feature).

mod cjk_fonts;
pub mod controller_panel;
mod cover;
mod drawer;
pub mod enhancements_panel;
pub mod focus;
pub mod free_games_modal;
pub mod ftue;
pub mod glyphs;
mod home;
mod icons;
pub mod join_modal;
mod layout;
mod logo;
pub(crate) mod model;
pub mod profile_picker;
mod room;
mod save_cards;
mod save_model;
pub(crate) mod theme;
mod ui;
pub(crate) mod widgets;

pub use cjk_fonts::{CJK_FALLBACK_FONT_KEY, MAX_SYSTEM_FONT_BYTES};
pub use cover::{cover_art, CoverArt, CoverMotif};
pub use layout::{
    compute_command_rail_rect, compute_drawer_rect, compute_floating_drawer_rect,
    compute_game_viewport_rect, ViewportRect, COMMAND_RAIL_WIDTH_PT,
};
pub use logo::{paint_app_mark, paint_controller_port};
pub use model::{
    AccessoriesState, BuildCenterUi, BuildConcurrency, BuildQueueActiveItem, BuildQueueRow,
    BuildQueueStage, BuildQueueUi, BuildQueueWaitingItem, BuildTrialUi, ChatLine, CheatRuleItem,
    ControllerFamily, ControllerPreset, ControllerStudioState, ControlsState, CouchCommand,
    CouchGame, CouchHomeSnapshot, CouchPort, DrawerTab, EngineMode, EnginePillTone,
    EngineStatusPill, EnhancementsState,
    ExportStatus, FastForwardHotkey, FeatureAvailability, FtueState, GameAspect, GameAudio,
    GameAudioChange, GameSettingsModalState, GameSnapshot, HdCoverageStats, HomeSettingsUi,
    HomeTab, HomebrewCatalogState, HomebrewGameItem, HomebrewInstallStatus, HomebrewShelfUi,
    HudUpscaleMode,
    InputGlyphSet, InternalResolution, InvitePreflightUi, LatencyPresetChoice, LatencyState,
    LaunchCard, LaunchRoute, LaunchStage, LinkQuality, LivePadPreview, LiveStats, LocalTextures,
    MemberGame, ModProfilePackageUi, ModProfilePreviewUi, MouseRouteMode, NativeSetupState,
    NativeSetupUi, NativeStatus,
    OfflineCheatsState, OpenRoomItem, OpenRoomStatus, P1AccessoryChoice, PakBackupItem,
    PortAccessoryStatus,
    PortHapticCapability, PortOccupant, PreflightCheckKind, PreflightCheckRow,
    PreflightCheckStatus, PresentModeOption, RemapListeningState, RoomInfo, RoomMember, RoomNotice,
    RoomPhase, SaveChipChoice, SaveStateBindings, SaveStates, SaveStatesAvailability,
    ScaleRecovery, SlotCardState, SmoothMotionState, StateSlot, StickCalibrationUiState,
    TextureAction, TextureConflictItem, TextureImportAction, TextureImportNrmInfo,
    TextureImportPreview, TextureImportRowItem, TextureInvalidItem, TextureMatchedItem,
    ThumbnailImage, Toast, UndoBanner, ViewFilter, VisualPreset, VisualsState, VoiceModeChoice,
    VoicePeerUi, VoiceState, WidescreenMode, PORTABLE_PREVIEW_ENGINE_NOTE,
};
pub use save_model::{UnloadableReason, THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH};
pub use theme::{
    build_font_definitions, default_font_definitions_with_cjk_fallback, UiScaleMode, ALERT, AMBER,
    BUILDING, CANVAS, EMERALD, FOCUS_RING, GLASS, HAIRLINE, HAIRLINE_STRONG, RAISED, READY,
    SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
pub use ui::{CouchFrame, CouchUi, RAW_ROM_EXTENSIONS, ROM_EXTENSIONS};

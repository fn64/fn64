//! Obsidian Cinema Desktop App UI: Home Library, De-Boxed 4P Online Room,
//! `Tab` Docked Couch Drawer, and Floating Smoked-Obsidian `F1` Quick Drawer.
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

mod cover;
mod drawer;
mod home;
mod icons;
mod layout;
mod logo;
mod model;
mod room;
mod save_cards;
mod save_model;
mod theme;
mod ui;
mod widgets;

pub use cover::{cover_art, CoverArt, CoverMotif};
pub use layout::{
    compute_drawer_rect, compute_floating_drawer_rect, compute_game_viewport_rect, ViewportRect,
};
pub use logo::{paint_app_mark, paint_controller_port};
pub use model::{
    AccessoriesState, BuildCenterUi, BuildQueueRow, BuildTrialUi, ChatLine, ControlsState,
    CouchCommand, CouchGame, CouchHomeSnapshot, CouchPort, DrawerTab, EngineMode, ExportStatus,
    FastForwardHotkey, GameAspect, GameSnapshot, HdCoverageStats, HomeTab, InternalResolution,
    InvitePreflightUi, LatencyPresetChoice, LatencyState, LaunchCard, LaunchRoute, LaunchStage,
    LinkQuality, LiveStats, LocalTextures, MemberGame, ModProfilePackageUi, ModProfilePreviewUi,
    MouseRouteMode, NativeStatus, P1AccessoryChoice, PakBackupItem, PortAccessoryStatus,
    PortHapticCapability, PortOccupant, PreflightCheckRow, PreflightCheckStatus, PresentModeOption,
    RoomInfo, RoomMember, RoomNotice, RoomPhase, SaveStateBindings, SaveStates,
    SaveStatesAvailability, ScaleRecovery, SlotCardState, SmoothMotionState, StateSlot,
    TextureAction, TextureConflictItem, TextureImportAction, TextureImportNrmInfo,
    TextureImportPreview, TextureImportRowItem, TextureInvalidItem, TextureMatchedItem,
    ThumbnailImage, Toast, UndoBanner, ViewFilter, VisualPreset, VisualsState, VoiceModeChoice,
    VoicePeerUi, VoiceState,
};
pub use save_model::{THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH};
pub use theme::{
    UiScaleMode, ALERT, AMBER, BUILDING, CANVAS, EMERALD, FOCUS_RING, GLASS, HAIRLINE,
    HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
pub use ui::{CouchFrame, CouchUi, ROM_EXTENSIONS};

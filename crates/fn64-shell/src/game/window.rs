//! The AppKit/winit main thread's half of a game session: the window, the
//! presenter, the overlay, and keyboard/gamepad input. It never touches
//! `fn64-abi` (every ABI owner is thread-local to `fn64-emu`); it presents
//! what [`super::protocol::FramePayload`] carries and reports each attempt.

use super::restart::Restart;
use super::protocol::{
    video_key, EmuCommand, ExitReport, FramePayload, PresentReport, PresentResult, ReadyInfo,
    Stage, UiState, VideoKey,
};
use crate::couch_dock::{CouchDock, DockHost};
use crate::diagnostics_export::{self, Event as DiagnosticEvent};
use crate::emulation_session::{EmulationSession, SessionEvent};
use crate::framebuffer::{self, FB_HEIGHT, FB_WIDTH};
use crate::gamepad::{Gamepads, InteractiveRemapCapture, RemapCaptureOutcome, RemapInputMode};
use crate::input_map::{InputConfig, N64Button, PadState};
use crate::overlay::{
    ControllerVisualizerState, InputVisualizerPosition, InputVisualizerSnapshot, Overlay,
};
use crate::present::Presenter;
#[cfg(not(fn64_game_linked))]
use crate::save_file::save_path_for_sha;
#[cfg(not(fn64_game_linked))]
use crate::save_lock::{in_use, IN_USE};
use crate::save_states::SaveStateBoard;
use crate::screenshot::AutoSaveScreenshotController;
use crate::video_config::RenderResolution;
use fn64_ui::couch::{
    AccessoriesState, ControllerPreset, ControllerStudioState, ControlsState, CouchCommand,
    EngineMode, FastForwardHotkey, GameAspect, InternalResolution, MouseRouteMode, NativeStatus,
    P1AccessoryChoice, PakBackupItem, PortAccessoryStatus, PortHapticCapability, SlotCardState,
    StateSlot,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::keyboard::KeyCode;
use winit::window::{CursorGrabMode, Window, WindowId};

pub(super) mod motion;
pub(super) mod textures;

pub(super) type EmuSession = EmulationSession<ReadyInfo, FramePayload, EmuCommand, ExitReport>;

/// Gamepad state only advances when gilrs is drained, and gilrs is not a
/// winit event source, so the idle window wakes at this cadence to poll it.
const GAMEPAD_POLL: Duration = Duration::from_millis(8);

/// Single source of truth for the shell's quick-save / quick-load hotkeys,
/// shared between `handle_key` and the Couch Drawer's binding readout.
pub(crate) const SAVE_STATE_KEY: KeyCode = KeyCode::F5;
pub(crate) const LOAD_STATE_KEY: KeyCode = KeyCode::F9;

/// Owned resolution of the active save/load hotkeys for the Couch Drawer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResolvedSaveBindings {
    pub save_key: Option<String>,
    pub load_key: Option<String>,
    pub note: Option<String>,
}

impl ResolvedSaveBindings {
    pub(crate) fn as_ui(&self) -> fn64_ui::couch::SaveStateBindings<'_> {
        fn64_ui::couch::SaveStateBindings {
            save_key: self.save_key.as_deref(),
            load_key: self.load_key.as_deref(),
            note: self.note.as_deref(),
        }
    }
}

fn bound_control_label(config: &InputConfig, code: KeyCode) -> Option<&'static str> {
    if let Some(button) = config
        .effective_keyboard()
        .iter()
        .find_map(|(button, &bound)| (bound == code).then_some(button.label()))
    {
        return Some(button);
    }
    config
        .effective_keyboard_stick()
        .iter()
        .find_map(|(dir, &bound)| (bound == code).then_some(dir.label()))
}

/// Resolve the actual currently-active save/load hotkeys from `config` and
/// session recording state, matching the exact gating in `WindowApp::handle_key`.
pub(crate) fn resolve_save_state_bindings(
    config: &InputConfig,
    recording_active: bool,
    replay_enabled: bool,
) -> ResolvedSaveBindings {
    if recording_active {
        return ResolvedSaveBindings {
            save_key: None,
            load_key: None,
            note: Some("Save/load hotkeys disabled while recording.".to_owned()),
        };
    }
    let mut conflicts = Vec::new();
    let resolve_one = |code: KeyCode, conflicts: &mut Vec<String>| -> Option<String> {
        let label = crate::overlay::key_label(code);
        if config.effective_screenshot_key() == Some(code) {
            conflicts.push(format!("{label} saves a screenshot"));
            None
        } else if replay_enabled
            && code == LOAD_STATE_KEY
            && crate::overlay::replay_shortcut_available(config, false, code)
        {
            conflicts.push(format!("{label} saves a clip. Load from Save States."));
            None
        } else if crate::overlay::shortcut_unbound(config, code) {
            Some(label)
        } else {
            let target = bound_control_label(config, code).unwrap_or("controller input");
            conflicts.push(format!("{label} is bound to {target}"));
            None
        }
    };
    let save_key = resolve_one(SAVE_STATE_KEY, &mut conflicts);
    let load_key = resolve_one(LOAD_STATE_KEY, &mut conflicts);
    let note = (!conflicts.is_empty()).then(|| conflicts.join("; "));
    ResolvedSaveBindings {
        save_key,
        load_key,
        note,
    }
}

/// Pointer movement threshold (physical pixels) before cursor motion switches
/// the active UI glyph family back to `KeyboardMouse`.
const GLYPH_POINTER_MOVE_THRESHOLD_PX: f64 = 2.0;

/// Analog stick deflection threshold above which gamepad activity switches the
/// active UI glyph family away from `KeyboardMouse`.
const GLYPH_STICK_ACTIVITY_THRESHOLD: f32 = 0.35;

/// Complete isolation predicate describing every UI state that must prevent
/// keyboard, gamepad, or raw mouse inputs from leaking into the N64 guest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GameInputIsolationState {
    pub overlay_open: bool,
    pub quick_drawer_open: bool,
    pub modal_or_ftue_open: bool,
    pub chat_text_focused: bool,
    pub remap_listening: bool,
}

impl GameInputIsolationState {
    /// True when keyboard inputs must not reach the emulated N64 controller.
    pub const fn blocks_keyboard(self) -> bool {
        self.overlay_open
            || self.quick_drawer_open
            || self.modal_or_ftue_open
            || self.chat_text_focused
            || self.remap_listening
    }

    /// True when gamepad inputs must not reach the emulated N64 controllers.
    pub const fn blocks_gamepad(self) -> bool {
        self.overlay_open
            || self.quick_drawer_open
            || self.modal_or_ftue_open
            || self.remap_listening
    }

    /// True when raw mouse capture deltas must not reach the emulated guest.
    pub const fn blocks_mouse_capture(self) -> bool {
        self.blocks_keyboard()
    }

    pub const fn gate_keyboard(self, kb: (u16, i8, i8)) -> (u16, i8, i8) {
        if self.blocks_keyboard() {
            (0, 0, 0)
        } else {
            kb
        }
    }

    pub const fn gate_gamepad(self, gp: (u16, i8, i8)) -> (u16, i8, i8) {
        if self.blocks_gamepad() {
            (0, 0, 0)
        } else {
            gp
        }
    }

    /// Merge keyboard and P1 gamepad inputs after enforcing UI isolation.
    pub const fn merge(self, kb: (u16, i8, i8), gp: (u16, i8, i8)) -> (u16, i8, i8) {
        let (kb_buttons, kb_x, kb_y) = self.gate_keyboard(kb);
        let (gp_buttons, gp_x, gp_y) = self.gate_gamepad(gp);
        let (sx, sy) = if gp_x != 0 || gp_y != 0 {
            (gp_x, gp_y)
        } else {
            (kb_x, kb_y)
        };
        (kb_buttons | gp_buttons, sx, sy)
    }
}

/// Last input modality interacted with by the user, driving single-device-pure
/// dynamic UI glyphs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LastInputDevice {
    #[default]
    KeyboardMouse,
    Gamepad,
}

/// Tracks the last-touched input device and connected P1 hardware family so the
/// active UI glyph set switches dynamically without ever mixing glyph families.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ActiveInputDeviceTracker {
    last_device: LastInputDevice,
    p1_family: Option<crate::gamepad::database::ControllerFamily>,
    last_pointer_px: Option<(f64, f64)>,
}

impl ActiveInputDeviceTracker {
    pub fn on_keyboard_or_pointer(&mut self) {
        self.last_device = LastInputDevice::KeyboardMouse;
    }

    /// Switch to `KeyboardMouse` only when cursor motion exceeds sub-pixel jitter.
    pub fn on_cursor_moved(&mut self, x: f64, y: f64) -> bool {
        let moved = match self.last_pointer_px {
            Some((px, py)) => {
                let dx = x - px;
                let dy = y - py;
                (dx * dx + dy * dy).sqrt() >= GLYPH_POINTER_MOVE_THRESHOLD_PX
            }
            None => true,
        };
        if moved {
            self.last_pointer_px = Some((x, y));
            self.last_device = LastInputDevice::KeyboardMouse;
        }
        moved
    }

    pub fn sync_p1_family(
        &mut self,
        family: Option<crate::gamepad::database::ControllerFamily>,
    ) {
        self.p1_family = family;
        if family.is_none() && self.last_device == LastInputDevice::Gamepad {
            self.last_device = LastInputDevice::KeyboardMouse;
        }
    }

    pub fn on_gamepad_activity(
        &mut self,
        family: Option<crate::gamepad::database::ControllerFamily>,
    ) {
        self.p1_family = family;
        if family.is_some() {
            self.last_device = LastInputDevice::Gamepad;
        }
    }

    #[cfg(test)]
    pub const fn last_device(&self) -> LastInputDevice {
        self.last_device
    }

    /// Single active glyph family for the current frame.
    pub const fn active_glyph_set(&self) -> fn64_ui::couch::InputGlyphSet {
        match (self.last_device, self.p1_family) {
            (LastInputDevice::Gamepad, Some(family)) => family.glyph_set(),
            _ => fn64_ui::couch::InputGlyphSet::KeyboardMouse,
        }
    }
}

/// Whether a raw gamepad button press should toggle the floating Quick Drawer
/// (`Guide`/`Home` = `Button::Mode`), respecting flight-recording locks.
pub(crate) fn should_toggle_quick_drawer_for_pad_press(
    pad_press: Option<gilrs::Button>,
    recording_active: bool,
) -> bool {
    !recording_active && pad_press == Some(gilrs::Button::Mode)
}

/// Zero local pad input whenever either the legacy Settings overlay or the
/// floating `F1` Quick Drawer is open so drawer navigation never leaks into gameplay.
#[cfg(all(test, unix, not(fn64_game_linked)))]
fn gate_game_pad_input(
    overlay_open: bool,
    quick_drawer_open: bool,
    resolved: (u16, i8, i8),
) -> (u16, i8, i8) {
    let isolation = GameInputIsolationState {
        overlay_open,
        quick_drawer_open,
        ..GameInputIsolationState::default()
    };
    isolation.gate_gamepad(resolved)
}

/// Minimal delegation seam allowing the controller studio to intercept
/// keyboard or gamepad presses during interactive button remapping.
#[allow(dead_code)]
pub(crate) trait RemapCaptureHook {
    fn is_listening(&self) -> bool {
        false
    }

    fn on_key_press(&mut self, _config: &mut InputConfig, _code: KeyCode) -> bool {
        false
    }

    fn on_pad_press(&mut self, _config: &mut InputConfig, _button: gilrs::Button) -> bool {
        false
    }

    fn poll(&mut self, _now: Instant) -> bool {
        false
    }
}

/// Default no-op [`RemapCaptureHook`] retained for unit tests.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub(crate) struct NoopRemapCaptureHook;

impl RemapCaptureHook for NoopRemapCaptureHook {}

impl RemapCaptureHook for InteractiveRemapCapture {
    fn is_listening(&self) -> bool {
        InteractiveRemapCapture::is_listening(self)
    }

    fn on_key_press(&mut self, config: &mut InputConfig, code: KeyCode) -> bool {
        InteractiveRemapCapture::on_key_press(self, config, code)
    }

    fn on_pad_press(&mut self, config: &mut InputConfig, button: gilrs::Button) -> bool {
        InteractiveRemapCapture::on_pad_press(self, config, button)
    }

    fn poll(&mut self, now: Instant) -> bool {
        InteractiveRemapCapture::poll(self, now)
    }
}

/// Action returned by [`AutoSaveScreenshotHook`] to the window loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum AutoSaveScreenshotAction {
    None,
    CaptureScreenshot,
    TriggerAutoSave,
}

/// Minimal delegation seam allowing periodic/on-exit auto-save and rebindable
/// screenshot hotkeys to hook into the window lifecycle.
#[allow(dead_code)]
pub(crate) trait AutoSaveScreenshotHook {
    fn on_periodic_tick(&mut self, _now: Instant, _in_match: bool) -> AutoSaveScreenshotAction {
        AutoSaveScreenshotAction::None
    }

    fn on_exit(&mut self, _in_match: bool) -> AutoSaveScreenshotAction {
        AutoSaveScreenshotAction::None
    }

    fn on_screenshot_hotkey(
        &mut self,
        _config: &InputConfig,
        _code: KeyCode,
    ) -> AutoSaveScreenshotAction {
        AutoSaveScreenshotAction::None
    }
}

/// Default no-op [`AutoSaveScreenshotHook`] retained for unit tests.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub(crate) struct NoopAutoSaveScreenshotHook;

impl AutoSaveScreenshotHook for NoopAutoSaveScreenshotHook {}

fn map_screenshot_action(
    action: crate::screenshot::AutoSaveScreenshotAction,
) -> AutoSaveScreenshotAction {
    match action {
        crate::screenshot::AutoSaveScreenshotAction::None => AutoSaveScreenshotAction::None,
        crate::screenshot::AutoSaveScreenshotAction::CaptureScreenshot => {
            AutoSaveScreenshotAction::CaptureScreenshot
        }
        crate::screenshot::AutoSaveScreenshotAction::TriggerAutoSave => {
            AutoSaveScreenshotAction::TriggerAutoSave
        }
    }
}

impl AutoSaveScreenshotHook for AutoSaveScreenshotController {
    fn on_periodic_tick(&mut self, now: Instant, in_match: bool) -> AutoSaveScreenshotAction {
        map_screenshot_action(crate::screenshot::AutoSaveScreenshotHook::on_periodic_tick(
            self, now, in_match,
        ))
    }

    fn on_exit(&mut self, in_match: bool) -> AutoSaveScreenshotAction {
        map_screenshot_action(crate::screenshot::AutoSaveScreenshotHook::on_exit(
            self, in_match,
        ))
    }

    fn on_screenshot_hotkey(
        &mut self,
        config: &InputConfig,
        code: KeyCode,
    ) -> AutoSaveScreenshotAction {
        map_screenshot_action(
            crate::screenshot::AutoSaveScreenshotHook::on_screenshot_hotkey(self, config, code),
        )
    }
}

/// Live Push-to-Talk state machine owned by the window thread.
///
/// Enforces two invariants:
/// 1. Any transition where UI takes input ownership (Quick Drawer, Settings
///    overlay, docked chat, or window blur) immediately releases held PTT so a
///    player can never latch a hot mic.
/// 2. PTT key-up events ALWAYS clear `key_held` regardless of whether UI
///    currently owns input.
#[derive(Debug, Default)]
struct LivePttState {
    /// `Some(false)` = listening for keyboard PTT key, `Some(true)` = listening
    /// for gamepad PTT button.
    remap_mode: Option<bool>,
    key_held: bool,
    pad_held: bool,
    sent_active: bool,
}

impl LivePttState {
    fn sync_command(&mut self) -> Option<CouchCommand> {
        let active = self.key_held || self.pad_held;
        if active == self.sent_active {
            None
        } else {
            self.sent_active = active;
            Some(CouchCommand::SetPushToTalk(active))
        }
    }

    fn clear_held(&mut self) -> Option<CouchCommand> {
        self.key_held = false;
        self.pad_held = false;
        self.sync_command()
    }

    fn cancel_remap(&mut self) -> bool {
        self.remap_mode.take().is_some()
    }

    #[cfg(test)]
    fn on_ui_took_input(&mut self, cancel_remap: bool) -> Option<CouchCommand> {
        if cancel_remap {
            self.remap_mode = None;
        }
        self.clear_held()
    }

    fn on_key_release(&mut self, config: &InputConfig, code: KeyCode) -> Option<CouchCommand> {
        if self.key_held
            && (config.effective_ptt_key() == Some(code) || config.ptt_key == Some(code))
        {
            self.key_held = false;
            return self.sync_command();
        }
        None
    }

    fn on_key_event(
        &mut self,
        config: &InputConfig,
        code: KeyCode,
        pressed: bool,
        ui_owns_input: bool,
    ) -> (bool, Option<CouchCommand>) {
        if !pressed {
            if let Some(cmd) = self.on_key_release(config, code) {
                return (true, Some(cmd));
            }
            if config.effective_ptt_key() == Some(code) {
                return (true, None);
            }
            return (false, None);
        }
        if !ui_owns_input && config.effective_ptt_key() == Some(code) {
            self.key_held = true;
            return (true, self.sync_command());
        }
        (false, None)
    }

    /// Intercept a keyboard press while listening for a keyboard PTT binding
    /// (called ahead of Quick Drawer event dispatch so non-function keys are
    /// never swallowed by the drawer).
    ///
    /// Returns `None` when not listening for a keyboard PTT binding; returns
    /// `Some(Some(message))` when bound or cancelled by `Esc`; returns
    /// `Some(None)` when a reserved shell key (`F1`/`F2`/`F3`/`F11`) was ignored.
    fn on_remap_key_press(
        &mut self,
        config: &mut InputConfig,
        code: KeyCode,
    ) -> Option<Option<String>> {
        if self.remap_mode != Some(false) {
            return None;
        }
        if code == KeyCode::Escape {
            self.remap_mode = None;
            return Some(Some("Cancelled Push-to-Talk remap.".to_owned()));
        }
        if matches!(code, KeyCode::F1 | KeyCode::F2 | KeyCode::F3 | KeyCode::F11) {
            return Some(None);
        }
        config.ptt_key = Some(code);
        config.save();
        self.remap_mode = None;
        let label = config.ptt_key_label();
        Some(Some(format!("Bound Push-to-Talk key to {label}.")))
    }
}

pub(super) struct WindowApp {
    session: Option<EmuSession>,
    joined: Option<std::thread::Result<ExitReport>>,
    title: String,
    icon_rgba: Vec<u8>,
    active_renderer: &'static str,
    engine: diagnostics_export::Engine,
    report_dir: std::path::PathBuf,
    census_armed: bool,
    needs_every_presentation: bool,
    pad: PadState,
    config: InputConfig,
    mouse_capture: crate::input_map::MouseCaptureController,
    fast_forward_held: bool,
    fast_forward_block_notified: bool,
    config_dir_override: Option<std::path::PathBuf>,
    active_p1_accessory: crate::cartridge_accessories::PortOneAccessory,
    saved_p1_accessory: crate::cartridge_accessories::PortOneAccessory,
    pak_backups: Vec<crate::controller_pak::PakBackupEntry>,
    pak_backup_status: Option<String>,
    pak_restore_busy: bool,
    video: crate::video_config::VideoConfig,
    presets: crate::video_config::PresetHistory,
    textures: Option<textures::TextureFolder>,
    audio: crate::audio_config::AudioConfig,
    audio_controls: Option<fn64_audio::AudioPresentationControls>,
    window_focused: bool,
    title_settings: Option<crate::title::TitleSettingsState>,
    mod_profile_pinned: bool,
    debug_ui_enabled: bool,
    debug_telemetry: Option<crate::flight_recorder::DebugUiTelemetry>,
    #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
    recording: std::sync::Weak<()>,
    gamepads: Gamepads,
    overlay: Overlay,
    window: Option<Arc<Window>>,
    surface_occluded: bool,
    window_minimized: bool,
    occlusion_epoch: u64,
    presenter: Option<Presenter>,
    frame_presenter: Option<crate::zoom_fill::FramePresenter>,
    replay: Option<crate::instant_replay::Replay>,
    replay_title_until: Option<Instant>,
    screenshot_dir: std::path::PathBuf,
    remap_capture: InteractiveRemapCapture,
    selected_controller_port: usize,
    ptt: LivePttState,
    last_remap_secs: Option<u8>,
    auto_save_screenshot: AutoSaveScreenshotController,
    input_device: ActiveInputDeviceTracker,
    last_quick_drawer_open: bool,
    dock_chat_keyboard_active: bool,
    /// Saved per-game Save Chip override (for restart notice).
    initial_save_chip: fn64_ui::couch::SaveChipChoice,
    saved_save_chip: fn64_ui::couch::SaveChipChoice,
    /// Per-ROM offline GameShark cheats loaded for the Drawer (offline only).
    offline_cheats: crate::memory_rules::GameSharkCheatSheet,
    cheats_status: Option<(String, bool)>,
    cheats_restart_required: bool,
    /// Taken from the mailbox, not yet presented.
    pending: Option<FramePayload>,
    /// Presentation-only host display pacer (`Native` / `30` / `60` / `120` Hz)
    /// decoupled from guest VI retrace and audio timing.
    display_pacer: crate::timing::HostDisplayPacer,
    /// Opt-in 120 Hz guarded 3D transform motion playout controller (Slice 1E).
    motion: motion::WindowMotionController,
    netplay_active: bool,
    staged_seq: Option<u64>,
    staged_render_scale: u32,
    staged_source_size: (u32, u32),
    staged_hd_coverage: Option<crate::geometry_playback::HdCoverageSnapshot>,
    staged_scale_fallback: Option<crate::stack::ScaleFallbackReason>,
    auto_scale: crate::zoom_fill::AutoScaleController,
    staged_timing_sample: Option<crate::stack::HudSample>,
    staged_heartbeat_due: bool,
    staged_visualizer_state: Option<ControllerVisualizerState>,
    save_chip: String,
    save_states: SaveStateBoard,
    pub(super) fullscreen: bool,
    pub(super) manage_saves: bool,
    pub(super) standalone: bool,
    input_seen: bool,
    overwrite: OverwriteConfirmation,
    /// The slot F5, F9 and the drawer act on.
    state_slot: StateSlot,
    hud_line: Option<String>,
    started: bool,
    sent_ui: Option<UiState>,
    sent_video: VideoKey,
    exit_path: &'static str,
    exit_code: Option<i32>,
    shutdown_sent: bool,
    restart: Restart,
    #[cfg(not(fn64_game_linked))]
    switching: Option<std::sync::mpsc::Receiver<Result<crate::relaunch::VettedRom, String>>>,
    on_screen: crate::leave::OnScreen,
    /// The game did not end, and the window has yet to show why.
    owes_a_warning: bool,
    #[cfg(not(fn64_game_linked))]
    native: Option<NativeBuild>,
    #[cfg(target_os = "macos")]
    thermal_sample: Option<Instant>,
    #[cfg(not(fn64_game_linked))]
    leaves_a_build: bool,
    /// Handed to the drawer when the window opens.
    room: Option<fn64_net::room::RoomLinkClient>,
}

/// The running ROM's native build, as the drawer reports and drives it.
#[cfg(not(fn64_game_linked))]
struct NativeBuild {
    builds: crate::aot_manager::AotManager,
    changed: Arc<std::sync::atomic::AtomicBool>,
    target: crate::aot_manager::EffectiveRomSource,
    /// This process already runs it.
    running: bool,
    /// Nothing compiles during a match.
    in_match: bool,
    paths: crate::profile_paths::ProfilePaths,
}

#[cfg(not(fn64_game_linked))]
impl NativeBuild {
    /// Whether another window plays that game. This one plays its own.
    fn is_open_elsewhere(&self, rom_sha256: &str, playing: Option<&str>) -> bool {
        in_use(&save_path_for_sha(self.paths.saves_dir(), rom_sha256))
            && playing != Some(rom_sha256)
    }

    /// Whether an automatic build could still help the next launch.
    fn is_unfinished(&self) -> bool {
        use crate::aot_manager::Phase;
        let settled = matches!(
            self.builds.phase_target(&self.target),
            Some(Phase::Ready | Phase::Declined | Phase::Failed(_))
        );
        ((!settled && !self.running) || self.builds.needs_observed_refresh_target(&self.target))
            && !self.in_match
            && self.builds.automatic() == Some(true)
    }

    /// Whether a newly flushed `observed/plan.json` from this session may spawn
    /// a background `RefreshObserved` upgrade build after the game exits.
    fn may_finish_observed_refresh(&self) -> bool {
        use crate::aot_manager::Phase;
        !self.in_match
            && self.builds.automatic() == Some(true)
            && self.builds.phase_target(&self.target) != Some(Phase::Declined)
    }

    /// Whether this process is building any game, if that may have changed
    /// since the last call.
    fn take_building(&self) -> Option<bool> {
        self.changed
            .swap(false, std::sync::atomic::Ordering::Acquire)
            .then(|| self.builds.is_building())
    }

    /// What choosing `mode` in the drawer does now. Both of its controls ask
    /// here.
    fn choose(&self, mode: EngineMode) -> EngineChoice {
        use crate::aot_manager::Phase;
        use EngineChoice::{Build, Note, Restart};
        match (mode, self.running) {
            (EngineMode::InstantPlay, true) => Restart,
            (EngineMode::LocalNativeAot, false) => {
                let phase = self.builds.phase_target(&self.target);
                // It may have crashed in another window since it was offered.
                if phase.as_ref().is_some_and(Phase::is_ready) {
                    return match self.builds.recheck_target(&self.target) {
                        Ok(()) => Restart,
                        Err(why) => Note(format!("Cannot restart in Native: {why}.")),
                    };
                }
                if let Some(reason) = self.builds.unavailable() {
                    return Note(format!("Cannot compile natively: {reason}."));
                }
                match phase {
                    Some(Phase::Untried | Phase::TrialQueued) => {
                        Build("The native version is built. fn64 tests it when you stop playing; restart to use it.")
                    }
                    _ if self.in_match => {
                        Build("The native version will be built after this match.")
                    }
                    _ => Build("Building in the background. Restart into Native after play once it passes testing."),
                }
            }
            _ => EngineChoice::Nothing,
        }
    }

    /// Remember `mode` for the restart that is to follow, and for every later
    /// launch. A refused restart changes nothing.
    fn prefer(&self, mode: EngineMode, restart: &Restart) -> Result<(), String> {
        restart.allowed()?;
        self.builds.prefer_target(&self.target, mode)
    }
}

#[cfg(not(fn64_game_linked))]
#[derive(Debug, PartialEq)]
enum EngineChoice {
    Nothing,
    Note(String),
    Build(&'static str),
    Restart,
}

impl WindowApp {
    pub(super) fn new(
        session: EmuSession,
        ready: ReadyInfo,
        settings: bool,
        room: Option<fn64_net::room::RoomLinkClient>,
        #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
        checked_pads: Option<Gamepads>,
    ) -> Self {
        let sent_video = video_key(&ready.video);
        let display_pacer =
            crate::timing::HostDisplayPacer::new(ready.video.effective_frame_rate().presentation());
        let mut overlay = Overlay::with_relay_url(ready.netplay_relay_url);
        overlay.diagnostics = diagnostics_export::Export::Ready;
        diagnostics_export::record(DiagnosticEvent::EngineSelected);
        if ready.netplay_active || ready.mod_profile_pinned {
            overlay.lock_simulation_settings();
        }
        if settings {
            overlay.before_game = true;
            overlay.open = true;
            overlay.select_tab(crate::overlay::Tab::Video);
        }
        let audio = ready.audio;
        if let Some(controls) = ready.audio_controls.as_ref() {
            audio.apply_to(controls, true);
        }
        let mut config = InputConfig::load_in(ready.config_dir_override.as_deref());
        config.set_active_game(ready.video.rom_sha.clone());
        session
            .mouse()
            .store_config(config.effective_mouse_routing());
        let active_p1_accessory = crate::cartridge_accessories::PortOneAccessory::decode(
            session.accessories().active_p1_code(),
        );
        let profile_paths = crate::profile_paths::ProfilePaths::from_config_override(
            ready.config_dir_override.as_deref(),
        );
        let pak_backups = ready
            .video
            .rom_sha
            .as_deref()
            .and_then(|sha| crate::controller_pak::list_backups(profile_paths.saves_dir(), sha).ok())
            .unwrap_or_default();
        #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
        let recording = checked_pads.is_some();
        #[cfg(any(not(feature = "play-recording"), fn64_game_linked))]
        let (checked_pads, recording): (Option<Gamepads>, bool) = (None, false);
        let mut gamepads = checked_pads.unwrap_or_else(Gamepads::new);
        gamepads
            .sticks
            .start(&config, !ready.netplay_active && !recording);
        gamepads.apply_rumble_config(&config);
        let auto_save_enabled = crate::profile_state::ProfileState::new(&profile_paths, None)
            .onboarding_state()
            .map(|state| state.auto_save_on_exit)
            .unwrap_or(true);
        ready.save_states.set_auto_save_enabled(auto_save_enabled);
        let initial_save_chip = ready
            .video
            .rom_sha
            .as_deref()
            .map(|sha| {
                crate::video_config::load_game_save_type(
                    ready.config_dir_override.as_deref(),
                    sha,
                )
            })
            .unwrap_or_default();
        let offline_cheats = ready
            .video
            .rom_sha
            .as_deref()
            .filter(|_| !ready.netplay_active && room.is_none())
            .map(|sha| {
                let path = profile_paths.offline_cheats_file(sha);
                crate::memory_rules::GameSharkCheatSheet::load_from_file(&path).unwrap_or_default()
            })
            .unwrap_or_default();
        Self {
            session: Some(session),
            joined: None,
            title: ready.title,
            icon_rgba: ready.icon_rgba,
            active_renderer: ready.active_renderer,
            engine: ready.engine,
            report_dir: profile_paths.bug_reports_dir(),
            census_armed: ready.census_armed,
            needs_every_presentation: ready.needs_every_presentation,
            pad: PadState::new(),
            config,
            mouse_capture: crate::input_map::MouseCaptureController::new(),
            fast_forward_held: false,
            fast_forward_block_notified: false,
            config_dir_override: ready.config_dir_override.clone(),
            active_p1_accessory,
            saved_p1_accessory: active_p1_accessory,
            pak_backups,
            pak_backup_status: None,
            pak_restore_busy: false,
            presets: Default::default(),
            textures: textures::TextureFolder::new_with_pin(
                &ready.video,
                &profile_paths,
                ready.mod_profile_pinned,
            ),
            video: ready.video,
            audio,
            audio_controls: ready.audio_controls,
            window_focused: true,
            title_settings: ready.title_settings,
            mod_profile_pinned: ready.mod_profile_pinned,
            debug_ui_enabled: ready.debug_ui_enabled,
            debug_telemetry: ready.debug_telemetry,
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            recording: ready.recording,
            gamepads,
            overlay,
            window: None,
            surface_occluded: false,
            window_minimized: false,
            occlusion_epoch: 0,
            presenter: None,
            frame_presenter: None,
            replay: None,
            replay_title_until: None,
            screenshot_dir: ready.screenshot_dir,
            remap_capture: InteractiveRemapCapture::new(),
            selected_controller_port: 0,
            ptt: LivePttState::default(),
            last_remap_secs: None,
            auto_save_screenshot: AutoSaveScreenshotController::new(auto_save_enabled),
            input_device: ActiveInputDeviceTracker::default(),
            last_quick_drawer_open: false,
            dock_chat_keyboard_active: false,
            initial_save_chip,
            saved_save_chip: initial_save_chip,
            offline_cheats,
            cheats_status: None,
            cheats_restart_required: false,
            pending: None,
            display_pacer,
            motion: motion::WindowMotionController::new(),
            netplay_active: ready.netplay_active,
            staged_seq: None,
            staged_render_scale: 1,
            staged_source_size: (FB_WIDTH as u32, FB_HEIGHT as u32),
            staged_hd_coverage: None,
            staged_scale_fallback: None,
            auto_scale: crate::zoom_fill::AutoScaleController::default(),
            staged_timing_sample: None,
            staged_heartbeat_due: false,
            staged_visualizer_state: None,
            save_chip: ready.save_chip,
            save_states: ready.save_states,
            fullscreen: false,
            manage_saves: false,
            standalone: false,
            input_seen: false,
            overwrite: OverwriteConfirmation::default(),
            state_slot: StateSlot::default(),
            hud_line: None,
            started: false,
            sent_ui: None,
            sent_video,
            exit_path: "platform-loop-exiting",
            exit_code: None,
            shutdown_sent: false,
            restart: Restart::new(ready.netplay_active),
            #[cfg(not(fn64_game_linked))]
            switching: None,
            on_screen: Default::default(),
            owes_a_warning: false,
            #[cfg(not(fn64_game_linked))]
            native: None,
            #[cfg(target_os = "macos")]
            thermal_sample: None,
            #[cfg(not(fn64_game_linked))]
            leaves_a_build: false,
            room,
        }
    }

    /// Build this ROM (base, soft-patched, or mod-profiled) natively, then the
    /// rest of the shelf, as far as the settings allow beside a game. The
    /// drawer reports and starts builds.
    #[cfg(not(fn64_game_linked))]
    pub(super) fn offer_native_build(
        &mut self,
        knobs: &crate::cli::Knobs,
        target: crate::aot_manager::EffectiveRomSource,
        running: bool,
    ) {
        use crate::aot_manager::{AotManager, EffectiveRomSource, Shelved};
        use crate::aot_policy::{Play, Source};
        let paths = knobs.profile_paths();
        let in_match = knobs.netplay.is_some();
        let play = if in_match { Play::Match } else { Play::Solo };
        let config_file = knobs.config_file();
        let changed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let notify = changed.clone();
        let builds = AotManager::new(
            &paths,
            config_file,
            knobs.native.beside_game,
            play,
            move || {
                notify.store(true, std::sync::atomic::Ordering::Release);
            },
        );
        match &target {
            EffectiveRomSource::BaseRom(rom) => {
                let mut shelf = vec![Shelved {
                    path: rom.clone(),
                    source: Source::Played,
                }];
                if builds.may_build_automatically() {
                    let others = crate::rom_shelf::build_candidates(&paths);
                    shelf.extend(others.into_iter().filter(|game| &game.path != rom));
                }
                builds.shelve(shelf);
            }
            EffectiveRomSource::SoftPatch { .. } | EffectiveRomSource::ModProfile { .. } => {
                let shelf = if builds.may_build_automatically() {
                    crate::rom_shelf::build_candidates(&paths)
                } else {
                    Vec::new()
                };
                builds.shelve_with_active_target(shelf, Some(target.clone()));
            }
        }
        if crate::before_play::builds_beside(knobs) && !running {
            builds.resume_target(target.clone());
        }
        self.native = Some(NativeBuild {
            changed,
            builds,
            target,
            running,
            in_match,
            paths,
        });
    }

    #[cfg(not(fn64_game_linked))]
    fn set_automatic_native(&mut self, on: bool) {
        let Some(native) = &self.native else {
            return;
        };
        if let Err(error) = native.builds.set_automatic(on) {
            self.couch_note(&format!("Cannot save this setting: {error}"));
        }
    }

    #[cfg(not(fn64_game_linked))]
    fn choose_engine(&mut self, mode: EngineMode) {
        let Some(native) = &self.native else {
            return;
        };
        match native.choose(mode) {
            EngineChoice::Nothing => {}
            EngineChoice::Note(text) => self.couch_note(&text),
            EngineChoice::Build(note) => {
                native.builds.request_target(native.target.clone());
                self.couch_note(note);
            }
            EngineChoice::Restart if self.census_armed => {
                self.couch_note("This measured run ends at its pump budget.");
            }
            EngineChoice::Restart => match native.prefer(mode, &self.restart) {
                Ok(()) => self.restart("restart-engine", None),
                Err(why) => self.couch_note(&why),
            },
        }
    }

    pub(super) fn active_renderer(&self) -> &'static str {
        self.active_renderer
    }

    fn send(&self, command: EmuCommand) {
        if let Some(session) = &self.session {
            // A refused send means `fn64-emu` already ended; its Exited wake
            // is (or was) queued and the loop exits through it.
            let _ = session.send(command);
        }
    }

    /// Ask `fn64-emu` to tear down and leave the event loop. Idempotent.
    fn shutdown(&mut self, event_loop: &ActiveEventLoop, path: &'static str, code: Option<i32>) {
        if code.is_some() {
            self.exit_code = code;
        }
        if !self.shutdown_sent {
            self.shutdown_sent = true;
            self.exit_path = path;
            self.send(EmuCommand::Shutdown {
                path,
                exit_code: code,
            });
        }
        event_loop.exit();
    }

    fn leave(&self, path: &'static str) {
        let read = self.on_screen.read(Instant::now());
        self.send(EmuCommand::Leave { path, read });
    }

    /// The player closes the game. `fn64-emu` decides whether that loses
    /// anything they have not read about: see `Shell::may_leave`.
    pub(super) fn close(&mut self, path: &'static str) {
        self.close_session(path, false);
    }

    /// The player chose Quit to Library. Standalone single-game launches have
    /// no Library shell and simply close cleanly.
    pub(super) fn return_to_library(&mut self, path: &'static str) {
        self.close_session(path, !self.standalone);
    }

    fn close_session(&mut self, path: &'static str, reopen_library: bool) {
        let auto_save_blocked = self.netplay_active || self.recording_active();
        if AutoSaveScreenshotHook::on_exit(&mut self.auto_save_screenshot, auto_save_blocked)
            == AutoSaveScreenshotAction::TriggerAutoSave
        {
            self.dispatch_save_auto();
        }
        #[cfg(not(fn64_game_linked))]
        {
            self.switching = None;
        }
        let notify = if reopen_library {
            self.restart.return_to_library(path)
        } else {
            self.restart.close(path)
        };
        if notify {
            self.leave(path);
        }
    }

    fn fail_presentation(
        &mut self,
        event_loop: &ActiveEventLoop,
        path: &'static str,
        error: crate::present::PresentError,
    ) {
        diagnostics_export::record(DiagnosticEvent::RendererFailed);
        crate::runtime_log::error(
            "video",
            format!("presentation_failed reason={path} error={error}"),
        );
        eprintln!("[fn64-shell] {path}: {error}");
        self.shutdown(event_loop, path, Some(1));
    }

    #[cfg(all(test, not(fn64_game_linked)))]
    pub(super) fn assert_replay_shutdown(&mut self) {
        self.video.instant_replay_override = Some(true);
        self.run_dock();
        assert!(self.replay.is_some());
        self.handle_key(KeyCode::F10, true);
        self.handle_key(KeyCode::F10, false);
        let notice = self.replay.as_ref().unwrap().wait_for_notice();
        assert_eq!(notice.unwrap_err(), "No recent replay frames yet");
        assert!(self.finish().is_some());
        assert!(self.replay.is_none(), "replay outlived the session");
        assert!(self.finish().is_none());
    }

    /// Shut `fn64-emu` down (if still running) and join it, keeping its
    /// outcome -- a panic included -- for [`Self::finish`]. Safe inside a
    /// native callback: it never unwinds. The emulation thread runs its ABI
    /// teardown before its TLS drops, even when it panicked; this only waits.
    fn join_session(&mut self) {
        // Both process exit and restart can bypass WindowApp's destructor.
        self.replay = None;
        if let Some(session) = self.session.take() {
            if !self.shutdown_sent {
                self.shutdown_sent = true;
                let _ = session.send(EmuCommand::Shutdown {
                    path: self.exit_path,
                    exit_code: self.exit_code,
                });
            }
            self.joined = Some(session.join());
        }
    }

    /// [`Self::join_session`], then surface the outcome. Called from ordinary
    /// Rust after the event loop returned, where an emulation-thread panic
    /// may resume unwinding.
    pub(super) fn finish(&mut self) -> Option<ExitReport> {
        // A build must not outlive this process image into a restart.
        #[cfg(not(fn64_game_linked))]
        let (clean_close, was_unfinished, can_finish_refresh) =
            if let Some(native) = self.native.take() {
                let clean_close = !self.restart.requested()
                    && !self.census_armed
                    && ["window-close", "escape-key", "return-to-library"]
                        .contains(&self.exit_path);
                let was_unfinished = native.is_unfinished();
                let can_finish_refresh = native.may_finish_observed_refresh();
                let unfinished = native.builds.shutdown();
                let saved = crate::rom_shelf::add_unfinished_builds(&native.paths, &unfinished);
                if let Err(error) = saved {
                    eprintln!("[fn64-shell] cannot record unfinished native builds: {error}");
                }
                (clean_close, was_unfinished, can_finish_refresh)
            } else {
                (false, false, false)
            };
        self.join_session();
        match self.joined.take()? {
            Ok(report) => {
                let perf = report.perf_summary;
                let (adapter_name, device_type, backend) = self
                    .presenter
                    .as_ref()
                    .map(|p| {
                        let info = p.adapter_info();
                        (
                            info.name.as_str(),
                            format!("{:?}", info.device_type),
                            format!("{:?}", info.backend),
                        )
                    })
                    .unwrap_or(("none", "None".to_owned(), "None".to_owned()));
                crate::runtime_log::info(
                    "perf",
                    format!(
                        "session_exit exit_path={} fields={} avg_ms={:.2} p95_ms={:.2} max_ms={:.2} over_budget={} adapter={:?} device_type={} backend={} render_scale={}x msaa={:?} renderer={}",
                        self.exit_path,
                        perf.fields_run,
                        perf.avg_ms,
                        perf.p95_ms,
                        perf.max_ms,
                        perf.over_budget_fields,
                        adapter_name,
                        device_type,
                        backend,
                        self.video.effective_scale_factor(),
                        self.video.effective_msaa(),
                        self.active_renderer,
                    ),
                );
                #[cfg(not(fn64_game_linked))]
                {
                    self.leaves_a_build = clean_close
                        && (was_unfinished || (can_finish_refresh && report.observed_plan_updated));
                    crate::native_start::ended();
                }
                Some(report)
            }
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Whether the player closed a game whose native build is to be finished
    /// now that nothing runs beside it.
    #[cfg(not(fn64_game_linked))]
    pub(super) fn leaves_a_build(&self) -> bool {
        self.leaves_a_build
    }

    pub(super) fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    pub(super) fn restart_requested(&self) -> bool {
        self.restart.requested()
    }

    pub(super) fn return_to_library_requested(&self) -> bool {
        self.restart.return_to_library_requested()
    }

    pub(super) fn next_rom(&self) -> Option<&crate::relaunch::VettedRom> {
        self.restart.next_rom()
    }

    /// Save and close this game, then start `next_rom` or the same one.
    fn restart(&mut self, why: &'static str, next_rom: Option<crate::relaunch::VettedRom>) {
        #[cfg(not(fn64_game_linked))]
        {
            self.switching = None;
        }
        match self.restart.request(why, next_rom) {
            Ok(true) => self.leave(why),
            Ok(false) => {}
            Err(refusal) => {
                self.couch_note(refusal);
                self.request_redraw_if_visible();
            }
        }
    }

    /// Switch to a dropped ROM through the ordinary restart path, so the
    /// running game's saves are flushed first. A file that cannot boot leaves
    /// the running game alone.
    #[cfg(not(fn64_game_linked))]
    fn switch_rom(&mut self, path: std::path::PathBuf) {
        if self.census_armed {
            println!(
                "[fn64-shell] dropped ROM IGNORED: FN64_PUMP_CENSUS is armed and this run ends \
                 at its pump budget"
            );
            return;
        }
        if let Err(reason) = self.restart.allowed() {
            self.couch_note(reason);
            return;
        }
        if self.restart.leaving().is_some() || self.switching.is_some() {
            self.couch_note("Wait for the current game check to finish.");
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let window = self.window.as_ref().map(Arc::downgrade);
        let spawned = std::thread::Builder::new()
            .name("fn64-rom-switch".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| crate::rom_drop::vet_rom(&path))
                    .unwrap_or_else(|_| Err(format!("{}: ROM discovery failed", path.display())));
                let _ = tx.send(result);
                if let Some(window) = window.and_then(|w| w.upgrade()) {
                    window.request_redraw();
                }
            });
        match spawned {
            Ok(_) => {
                self.switching = Some(rx);
                self.couch_note("Checking game\u{2026}");
            }
            Err(error) => self.couch_note(&format!("Cannot check game: {error}")),
        }
        self.request_redraw_if_visible();
    }

    #[cfg(not(fn64_game_linked))]
    fn poll_switch(&mut self) {
        // Closing or restarting drops this request's receiver. A late validation
        // cannot replace the player's newer decision, even if leaving was refused.
        let Some(rx) = &self.switching else { return };
        let result = match rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => Err("Game check stopped. Try opening the file again.".to_owned()),
            Ok(result) => result,
        };
        self.switching = None;
        if let Err(reason) = self.restart.allowed() {
            self.couch_note(reason);
            return;
        }
        match result {
            Ok(rom)
                if self.native.as_ref().is_some_and(|own| {
                    own.is_open_elsewhere(&rom.sha256, self.video.rom_sha.as_deref())
                }) =>
            {
                self.couch_note(IN_USE);
            }
            Ok(rom) => self.restart("dropped-rom", Some(rom)),
            Err(error) => {
                crate::runtime_log::warn("intake", "ROM rejected (switch)");
                self.couch_note(&error);
                eprintln!("[fn64-shell] dropped file rejected, game continues: {error}");
            }
        }
        self.request_redraw_if_visible();
    }

    fn drawer_visible(&mut self) -> bool {
        self.presenter
            .as_mut()
            .and_then(Presenter::dock_mut)
            .as_deref()
            .is_some_and(CouchDock::visible)
    }

    fn apply_cursor_capture_to_window(&self, captured: bool) -> bool {
        let Some(window) = self.window.as_ref() else {
            return false;
        };
        if captured {
            let grabbed = window
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined));
            if grabbed.is_ok() {
                window.set_cursor_visible(false);
                true
            } else {
                false
            }
        } else {
            let _ = window.set_cursor_grab(CursorGrabMode::None);
            window.set_cursor_visible(true);
            false
        }
    }

    fn release_mouse_capture(&mut self) {
        self.apply_cursor_capture_to_window(false);
        if let Some(session) = &self.session {
            session.mouse().clear();
        }
    }

    fn recording_active(&self) -> bool {
        #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
        {
            self.recording.strong_count() != 0
        }
        #[cfg(any(not(feature = "play-recording"), fn64_game_linked))]
        {
            false
        }
    }

    fn live_mouse_input_allowed(&self) -> bool {
        !self.recording_active()
            && self
                .session
                .as_ref()
                .is_none_or(|s| s.mouse().accepts_live_input())
    }

    fn reconcile_mouse_capture(&mut self) {
        let drawer_visible = self.drawer_visible();
        let isolation = self.input_isolation();
        let target = self.config.effective_mouse_routing().target;
        let live_allowed = self.live_mouse_input_allowed();
        if self
            .mouse_capture
            .reconcile(
                target,
                self.window_focused,
                isolation.blocks_mouse_capture(),
                drawer_visible,
                live_allowed,
            )
            .is_some()
        {
            self.release_mouse_capture();
        }
    }

    fn effective_fast_forward_block_reason(&mut self) -> Option<&'static str> {
        let in_room = self
            .presenter
            .as_mut()
            .and_then(Presenter::dock_mut)
            .as_deref()
            .is_some_and(CouchDock::in_room);
        if in_room {
            return crate::emulation_session::FastForwardBlockReason::Netplay.reason_text();
        }
        self.session
            .as_ref()
            .and_then(|s| s.fast_forward().block_reason().reason_text())
    }

    fn set_fast_forward_held(&mut self, held: bool) {
        let allowed = held && self.effective_fast_forward_block_reason().is_none();
        if self.fast_forward_held == allowed {
            return;
        }
        self.fast_forward_held = allowed;
        if let Some(session) = &self.session {
            session.fast_forward().set_requested(allowed);
        }
        // Wake fn64-emu immediately if it is sleeping on a normal field deadline.
        self.invalidate_present_cache();
        self.request_redraw_if_visible();
    }

    fn refresh_pak_backups(&mut self) {
        let Some(sha) = self.video.rom_sha.as_deref() else {
            self.pak_backups.clear();
            return;
        };
        let paths = crate::profile_paths::ProfilePaths::from_config_override(
            self.config_dir_override.as_deref(),
        );
        match crate::controller_pak::list_backups(paths.saves_dir(), sha) {
            Ok(list) => self.pak_backups = list,
            Err(err) => {
                self.pak_backup_status = Some(format!("Cannot list backups: {err}"));
            }
        }
    }

    fn quick_drawer_visible(&self) -> bool {
        self.presenter
            .as_ref()
            .and_then(Presenter::dock)
            .is_some_and(CouchDock::quick_visible)
    }

    fn input_isolation(&self) -> GameInputIsolationState {
        let docked_open = self
            .presenter
            .as_ref()
            .and_then(Presenter::dock)
            .is_some_and(CouchDock::docked_visible);
        let quick_chat_open = self
            .presenter
            .as_ref()
            .and_then(Presenter::dock)
            .is_some_and(CouchDock::quick_chat_open);
        GameInputIsolationState {
            overlay_open: self.overlay.open,
            quick_drawer_open: self.quick_drawer_visible(),
            modal_or_ftue_open: self.overlay.before_game,
            chat_text_focused: quick_chat_open || (docked_open && self.dock_chat_keyboard_active),
            remap_listening: self.remap_capture.is_listening() || self.ptt.remap_mode.is_some(),
        }
    }

    fn reconcile_quick_drawer_transition(&mut self) {
        let now_open = self.quick_drawer_visible();
        if now_open == self.last_quick_drawer_open {
            return;
        }
        self.last_quick_drawer_open = now_open;
        if now_open {
            // Clear held keys, live PTT, and cursor capture so nothing latches.
            self.pad.clear();
            self.set_fast_forward_held(false);
            self.clear_live_ptt();
            if self.mouse_capture.on_drawer_visibility_changed(true) {
                self.release_mouse_capture();
            }
        } else {
            // Cancel any in-progress quick-drawer remap, PTT capture, or stick sweep.
            let _ = self.remap_capture.cancel();
            self.ptt.cancel_remap();
            self.last_remap_secs = None;
            self.gamepads.sticks.cancel_studio_sweep();
            // Suppress P1 until UI nav buttons release so closing via B/Guide/F1
            // never leaks an accidental button edge into gameplay.
            self.gamepads.suppress_p1_until_nav_release();
        }
        self.invalidate_present_cache();
    }

    fn ui_owns_input(&self) -> bool {
        self.input_isolation().blocks_keyboard()
    }

    fn ui_blocks_game_input(&self) -> bool {
        self.input_isolation().blocks_gamepad()
    }

    fn merged_input(&self) -> (u16, i8, i8) {
        let kb = self.pad.resolve();
        let gp = self.gamepads.resolve(&self.config);
        self.input_isolation().merge(kb, gp)
    }

    /// Publish everything `fn64-emu` reads from this side after a handler
    /// may have changed it: the pad level, the UI state, the video settings.
    fn sync(&mut self) {
        self.reconcile_quick_drawer_transition();
        self.reconcile_mouse_capture();
        if self.fast_forward_held
            && (self.overlay.open
                || !self.window_focused
                || self.drawer_visible()
                || self.effective_fast_forward_block_reason().is_some())
        {
            self.set_fast_forward_held(false);
        }
        if (self.ptt.key_held || self.ptt.pad_held)
            && (!self.window_focused || self.overlay.open || self.ui_owns_input())
        {
            self.clear_live_ptt();
        }
        let restore_done = self
            .session
            .as_ref()
            .and_then(|session| session.accessories().take_pak_restore_result());
        if let Some(result) = restore_done {
            self.pak_restore_busy = false;
            match result {
                Ok(name) => {
                    self.refresh_pak_backups();
                    let msg = format!("Restored backup {name}. Restart to reload cleanly.");
                    self.pak_backup_status = Some(msg.clone());
                    self.save_states.post(msg, false);
                }
                Err(err) => {
                    let msg = format!("Controller Pak restore failed: {err}");
                    self.pak_backup_status = Some(msg.clone());
                    self.save_states.post(msg, true);
                }
            }
            self.request_redraw_if_visible();
        }
        if let Some(session) = &self.session {
            session
                .mouse()
                .store_config(self.config.effective_mouse_routing());
            session
                .fast_forward()
                .set_requested(self.fast_forward_held);
            session
                .port_mask()
                .store_mask(self.gamepads.connected_port_mask());
            session.pad().store_port(0, self.merged_input());
            let ui_blocks = self.ui_blocks_game_input();
            for port in 1..4 {
                let state = if ui_blocks {
                    (0, 0, 0)
                } else {
                    self.gamepads.resolve_port(port, &self.config)
                };
                session.pad().store_port(port, state);
            }
            self.gamepads.sync_rumble(session.rumble_mask());
        }
        let ui = UiState {
            overlay_active: self.overlay.active(&self.video),
            surface_occluded: self.surface_occluded,
            window_minimized: self.window_minimized,
            window_focused: self.window_focused,
            window_open: self.window.is_some(),
            occlusion_epoch: self.occlusion_epoch,
        };
        if self.sent_ui != Some(ui) {
            self.sent_ui = Some(ui);
            self.send(EmuCommand::Ui(ui));
        }
        let key = video_key(&self.video);
        if key != self.sent_video {
            self.sent_video = key;
            let effective_rate = self.video.effective_frame_rate();
            if self.display_pacer.set_target(effective_rate.presentation()) {
                let compat = self.video.frame_rate_compatibility();
                println!(
                    "[fn64-shell] frame rate -> {} ({}: {})",
                    effective_rate.label(),
                    compat.short_badge(),
                    compat.detail_text()
                );
            }
            self.send(EmuCommand::Video(Box::new(self.video.clone())));
        }
        let motion_ctx = self.motion_context();
        self.motion
            .sync_context(motion_ctx, self.video.geometry_control.as_ref());
        self.overlay.set_motion_status(
            self.motion.is_subframe_active(),
            self.motion.inactive_reason(),
        );
    }

    fn motion_context(&mut self) -> motion::MotionContext {
        let drawer_visible = self.drawer_visible();
        let in_room = self
            .presenter
            .as_mut()
            .and_then(Presenter::dock_mut)
            .as_deref()
            .is_some_and(CouchDock::in_room);
        let has_shared_device = self
            .presenter
            .as_ref()
            .is_some_and(|px| px.geometry_device().is_some());
        motion::MotionContext {
            motion_setting: self.video.effective_motion_interpolation(),
            frame_rate: self.video.effective_frame_rate(),
            scale: self.video.effective_scale(),
            upscale_style: self.video.effective_upscale_style(),
            msaa: self.video.effective_msaa(),
            has_wgpu_geometry: self.video.geometry_control.is_some(),
            has_shared_device,
            overlay_open: self.overlay.open,
            drawer_visible,
            surface_occluded: self.surface_occluded,
            netplay_active: self.netplay_active || in_room,
            fast_forward_active: self.fast_forward_held,
            needs_every_presentation: self.needs_every_presentation,
        }
    }

    /// Present one ready resident 120 Hz interpolated subframe without
    /// synthesizing a guest `FramePayload`, emitting a second `PreparedRecord`,
    /// touching audio/input/saves, or altering ordinary staged `Stage::Keep` state.
    fn present_motion_subframe(
        &mut self,
        event_loop: &ActiveEventLoop,
        resident: &fn64_render_wgpu::GpuComposedImage,
        alpha: fn64_render_wgpu::interpolation::RationalAlpha,
    ) {
        // Gate on `!overlay.active(&self.video)` and `!self.drawer_visible()`
        // so F3 HUD, toasts, input visualizer, Tab docked drawer, and Floating
        // F1 Quick Drawer never flicker at 120 Hz.
        if self.surface_occluded || self.overlay.active(&self.video) || self.drawer_visible() {
            return;
        }
        let (Some(window), Some(presenter)) = (&self.window, &mut self.presenter) else {
            return;
        };
        if !presenter.owns_resident_image(resident) {
            self.motion.note_subframe_present_outcome(
                alpha,
                false,
                self.video.geometry_control.as_ref(),
            );
            return;
        }
        let frame_presenter = self
            .frame_presenter
            .get_or_insert_with(|| crate::zoom_fill::FramePresenter::new(presenter));
        let size = window.inner_size();
        match frame_presenter.render_resident_motion(
            presenter,
            resident.texture(),
            (size.width.max(1), size.height.max(1)),
            &self.video,
            self.replay.as_mut(),
        ) {
            Ok(outcome) => {
                self.motion.note_subframe_present_outcome(
                    alpha,
                    outcome.submitted(),
                    self.video.geometry_control.as_ref(),
                );
            }
            Err(error) => {
                self.fail_presentation(event_loop, "motion-subframe-presentation-failed", error);
            }
        }
    }

    pub(super) fn note_occlusion(&mut self, occluded: bool) {
        if self.surface_occluded != occluded {
            self.occlusion_epoch += 1;
        }
        self.surface_occluded = occluded;
        if let Some(presenter) = &mut self.presenter {
            presenter.set_occluded(occluded);
        }
        self.cover_warnings(occluded);
        self.invalidate_present_cache();
    }

    fn cover_warnings(&mut self, covered: bool) {
        let dock = self.presenter.as_mut().and_then(Presenter::dock_mut);
        self.owes_a_warning |= self.on_screen.cover(covered) && dock.is_some();
    }

    fn invalidate_present_cache(&self) {
        self.send(EmuCommand::InvalidatePresentCache);
    }

    fn request_redraw_if_visible(&self) {
        if !self.surface_occluded {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    fn start_game_surface(&mut self, event_loop: &ActiveEventLoop) {
        if self.overlay.before_game || self.surface_occluded || self.needs_every_presentation {
            return;
        }
        if let Some(presenter) = &mut self.presenter {
            if let Err(error) = presenter.enable_nonblocking_acquisition() {
                self.fail_presentation(event_loop, "presentation-worker-failed", error);
            }
        }
    }

    /// Guest/host wall time begins only after the window, presenter and
    /// prewarmed presentation path exist and the pre-game settings closed.
    fn begin_game(&mut self, event_loop: &ActiveEventLoop) {
        if self.started || self.overlay.before_game || self.presenter.is_none() {
            return;
        }
        self.started = true;
        self.sync();
        let (worker_presentation, gpu_backend, gpu_adapter) = match self.presenter.as_ref() {
            Some(px) => (
                px.supports_worker_presentation(),
                px.backend_key(),
                Some(px.adapter_info().name.clone()),
            ),
            None => (false, self.active_renderer, None),
        };
        self.send(EmuCommand::Start {
            worker_presentation,
            gpu_backend,
            gpu_adapter,
        });
        self.start_game_surface(event_loop);
    }

    fn take_frame(&mut self) {
        if let Some(mut frame) = self.session.as_ref().and_then(EmuSession::take_frame) {
            if let Some(older) = self.pending.take() {
                crate::perf::note_window_replacement();
                if matches!(frame.stage, Stage::Keep) {
                    frame.record.picture_at = older.record.picture_at;
                    frame.stage = older.stage;
                    frame.record.carry_play_picture_from(&older.record);
                }
            }
            self.pending = Some(frame);
        }
    }

    fn stage(presenter: &mut Presenter, stage: Stage) {
        match stage {
            Stage::Native {
                rgba,
                width,
                height,
            } => {
                presenter.resize_buffer(width, height);
                presenter.frame_mut().copy_from_slice(&rgba);
            }
            Stage::PostVi(picture) => presenter.stage_geometry(picture),
            Stage::Keep => {}
        }
    }

    /// Stage the newest frame (if any) and submit; report the attempt.
    fn present(&mut self, event_loop: &ActiveEventLoop) {
        let started = Instant::now();
        let Some(presenter) = self.presenter.as_mut() else {
            return;
        };
        let fresh = self.pending.take();
        if fresh.is_some() {
            if let Some(dock) = presenter.dock_mut() {
                dock.count_frame();
            }
        }
        #[cfg(feature = "field-costs")]
        let capture = fresh
            .as_ref()
            .and_then(|frame| frame.record.census_origin)
            .filter(|_| crate::pump_census::collect_field_costs())
            .map(|_| {
                crate::pump_census::field_costs::Capture::start(
                    fn64_runtime::field_costs::Picture::Window,
                )
            });
        let mut record = None;
        let mut defer_for_monotonic_motion = false;
        let overlay_active_now = self.overlay.active(&self.video)
            || presenter.dock_mut().as_deref().is_some_and(CouchDock::visible);
        if let Some(frame) = fresh {
            record = Some(frame.record);
            let motion_stage_field = match &frame.stage {
                Stage::PostVi(picture) => Some(picture.field.share_native_field()),
                _ => None,
            };
            #[cfg(feature = "field-costs")]
            let staging = if matches!(&frame.stage, Stage::Keep) {
                None
            } else {
                fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::Stage)
            };
            Self::stage(presenter, frame.stage);
            #[cfg(feature = "field-costs")]
            drop(staging);
            self.staged_seq = Some(frame.seq);
            self.video.field_camera = frame.field_camera;
            self.video.staged_render_scale = frame.staged_render_scale;
            self.staged_render_scale = frame.staged_render_scale;
            self.staged_hd_coverage = frame.hd_coverage;
            let source_changed = self.staged_source_size != frame.native_source_size;
            self.staged_source_size = frame.native_source_size;
            if source_changed {
                self.note_auto_scale_viewport(started);
            }
            self.staged_scale_fallback = frame.scale_fallback;
            self.staged_timing_sample = frame.timing_sample;
            self.staged_heartbeat_due = frame.heartbeat_due;
            self.staged_visualizer_state = frame.visualizer_state;
            self.hud_line = frame.hud_line;
            if let Some(telemetry) = frame.debug_telemetry {
                self.debug_telemetry = Some(telemetry);
            }
            let action = self.motion.on_guest_frame(
                started,
                motion_stage_field.as_ref(),
                frame.motion_pair,
                self.video.geometry_control.as_ref(),
                overlay_active_now,
            );
            defer_for_monotonic_motion = matches!(
                action,
                motion::GuestFramePresentAction::DeferCurrentForMonotonicInterpolation
            );
        } else {
            self.staged_heartbeat_due = false;
        }
        let Some(seq) = self.staged_seq else {
            if !self.save_states.snapshot().warnings.is_empty() {
                self.present_warnings(event_loop);
            }
            return;
        };
        let overlay_open_before = self.overlay.open;
        if let Some(presenter) = self.presenter.as_mut() {
            presenter.sample_live_preview(seq);
        }
        self.run_dock();
        let input_visualizer = self
            .video
            .input_overlay_visible()
            .then_some(self.staged_visualizer_state)
            .flatten()
            .map(|state| InputVisualizerSnapshot {
                position: InputVisualizerPosition::BottomLeft,
                state,
            });
        let frame_presenter = self.frame_presenter.get_or_insert_with(|| {
            crate::zoom_fill::FramePresenter::new(self.presenter.as_ref().expect("checked above"))
        });
        let render_result = if self.surface_occluded {
            Ok(crate::present::PresentOutcome::Skipped)
        } else if self.overlay.active(&self.video) {
            let window = self
                .window
                .as_ref()
                .expect("window exists with a presenter");
            // Built only when the HUD is actually up, so the readout cannot
            // perturb the timings it reports.
            let hud = self.video.hud_visible().then(|| {
                let texture = self.presenter.as_ref().expect("checked above").texture();
                let profile = crate::widescreen::profile_id();
                let camera_setting = profile.map(|_| crate::widescreen::requested_aspect());
                crate::overlay::HudReadout {
                    profile,
                    geometry_supported: self.video.geometry_control.is_some(),
                    scale_shortcut: crate::overlay::shortcut_unbound(&self.config, KeyCode::F4),
                    geometry: crate::overlay::geometry_readout(
                        self.video
                            .geometry_control
                            .as_ref()
                            .map(|_| self.video.effective_scale()),
                        self.staged_render_scale,
                        texture.width(),
                        texture.height(),
                    ),
                    camera: crate::overlay::camera_readout(self.video.field_camera, camera_setting),
                    frame_rate: crate::overlay::frame_rate_readout(
                        self.video.effective_frame_rate(),
                        self.video.frame_rate_compatibility(),
                    ),
                    identity: crate::stack::hud_identity(self.active_renderer),
                    live: self.hud_line.clone(),
                    alarm: self.active_renderer == "reference-fallback",
                }
            });
            let debug = self.debug_ui_enabled.then(|| {
                self.debug_telemetry
                    .as_ref()
                    .map(|t| t.as_ui_snapshot(self.active_renderer))
                    .unwrap_or_else(|| fn64_ui::DebugSnapshot {
                        active_renderer: self.active_renderer,
                        ..fn64_ui::DebugSnapshot::default()
                    })
            });
            self.overlay
                .set_controls_context(crate::overlay::OverlayControlsContext {
                    game_title: (!self.title.is_empty()).then_some(self.title.as_str()),
                    saved_p1_accessory: to_ui_p1_accessory(self.saved_p1_accessory),
                    active_p1_accessory: to_ui_p1_accessory(self.active_p1_accessory),
                    pak_locked_reason: self
                        .mod_profile_pinned
                        .then_some("Frozen by active mod profile until relaunch."),
                });
            let res = self.overlay.render_over(
                self.presenter.as_mut().expect("checked above"),
                window,
                &mut self.config,
                &mut self.video,
                &mut self.audio,
                self.audio_controls.as_ref(),
                self.window_focused,
                &mut self.gamepads,
                hud.as_ref(),
                input_visualizer,
                self.title_settings.as_mut(),
                debug,
                frame_presenter,
            );
            for cmd in self.overlay.take_debug_commands() {
                self.send(EmuCommand::Debug(cmd));
            }
            if self.overlay.take_diagnostic_requested() {
                self.export_diagnostics();
            }
            if let Some(choice) = self.overlay.take_pending_pak_choice() {
                self.apply_couch_command(CouchCommand::SetP1Accessory(choice));
            }
            if self.overlay.take_pending_pak_restart() {
                self.restart("restart-accessory", None);
            }
            if self.overlay.take_restart_requested() {
                self.restart("user-restart-now", None);
            }
            res
        } else if defer_for_monotonic_motion {
            // Pair `(A, B)` is locked for monotonic interpolation: keep `A`
            // visible on screen instead of flashing `B` ahead of `A → B`
            // subframes (`B` remains staged for instant cut/snap fallback).
            Ok(crate::present::PresentOutcome::Skipped)
        } else {
            let window = self
                .window
                .as_ref()
                .expect("window exists with a presenter");
            let size = window.inner_size();
            frame_presenter.render(
                self.presenter.as_mut().expect("checked above"),
                (size.width.max(1), size.height.max(1)),
                &self.video,
            )
        };
        #[cfg(feature = "field-costs")]
        let costs = capture.map(crate::pump_census::field_costs::Capture::finish);
        let ended = Instant::now();
        let result = match &render_result {
            Ok(outcome) if outcome.submitted() => PresentResult::Submitted {
                before_reconfigure: matches!(
                    outcome,
                    crate::present::PresentOutcome::PresentedBeforeReconfigure
                ),
            },
            Ok(_) => PresentResult::Skipped,
            Err(_) => PresentResult::Failed,
        };
        if matches!(result, PresentResult::Submitted { .. }) {
            if let (Some(replay), Some(presenter), Some(renderer)) =
                (&mut self.replay, &self.presenter, &mut self.frame_presenter)
            {
                replay.capture(
                    presenter.device(),
                    presenter.queue(),
                    renderer,
                    &self.video,
                    ended,
                );
            }
            self.note_warnings_on_screen(ended);
        }
        let overlay_active_after = self.overlay.active(&self.video);
        let game_surface = !overlay_open_before && !overlay_active_after;
        let stage_sha256 = if self.staged_heartbeat_due
            && self.census_armed
            && game_surface
            && matches!(result, PresentResult::Submitted { .. })
        {
            use sha2::Digest as _;
            match self
                .presenter
                .as_mut()
                .expect("checked above")
                .staged_rgba8()
            {
                Ok(staged) => Some(format!("{:x}", sha2::Sha256::digest(&*staged))),
                Err(error) => {
                    eprintln!("[fn64-shell] stage_sha256 readback failed: {error}");
                    None
                }
            }
        } else {
            None
        };
        self.send(EmuCommand::Presented(PresentReport {
            seq,
            record,
            started,
            ended,
            result,
            overlay_open_before,
            overlay_open_after: self.overlay.open,
            overlay_active_after,
            #[cfg(feature = "field-costs")]
            costs: costs.map(Box::new),
            stage_sha256,
        }));
        if let Err(error) = render_result {
            self.fail_presentation(event_loop, "game-presentation-failed", error);
        }
    }

    /// Show the drawer's warnings before the game has a picture. `fn64-emu`
    /// hears nothing of it: no field is in it.
    fn present_warnings(&mut self, event_loop: &ActiveEventLoop) {
        if self.surface_occluded {
            return;
        }
        self.run_dock();
        let (Some(window), Some(presenter), Some(frame)) =
            (&self.window, &mut self.presenter, &mut self.frame_presenter)
        else {
            return;
        };
        let size = window.inner_size();
        let size = (size.width.max(1), size.height.max(1));
        match frame.render(presenter, size, &self.video) {
            Ok(outcome) if outcome.submitted() => self.note_warnings_on_screen(Instant::now()),
            Ok(_) => {}
            Err(error) => self.fail_presentation(event_loop, "warning-presentation-failed", error),
        }
    }

    fn note_warnings_on_screen(&mut self, now: Instant) {
        if let Some(dock) = self.presenter.as_mut().and_then(Presenter::dock_mut) {
            self.on_screen.show(dock.warnings(), now);
            self.owes_a_warning = false;
        }
    }

    /// The game goes on because leaving would lose something. Put the window
    /// where the player reads what: the settings would cover it.
    pub(super) fn show_why_the_game_stays(&mut self) {
        println!("[fn64-shell] the game goes on: leaving would lose unsaved progress");
        self.restart.stays();
        let dock = self.presenter.as_mut().and_then(Presenter::dock_mut);
        self.owes_a_warning = dock.is_some();
        if !self.owes_a_warning {
            // The log is all there is in a window without the drawer.
            let warnings = self.save_states.snapshot().warnings;
            for text in warnings.values() {
                println!("[fn64-shell] {text}");
            }
            self.on_screen.show(&warnings, Instant::now());
        }
        if self.overlay.open {
            self.overlay.close();
            self.gamepads.suppress_p1_until_nav_release();
        }
        // Windows does not report a minimized window as occluded.
        let out_of_sight =
            |window: &&Arc<Window>| self.surface_occluded || window.is_minimized() == Some(true);
        if let Some(window) = self.window.as_ref().filter(out_of_sight) {
            window.set_minimized(false);
            window.focus_window();
        }
        self.invalidate_present_cache();
        self.request_redraw_if_visible();
    }

    fn replay_toast(&mut self, result: Result<String, String>) {
        if let Some(dock) = self.presenter.as_mut().and_then(Presenter::dock_mut) {
            dock.replay_toast(result);
        } else if let Some(window) = &self.window {
            let text = result.unwrap_or_else(|error| error);
            eprintln!("[fn64-shell] {text}");
            window.set_title(&format!("{} — {text}", self.title));
            self.replay_title_until = Some(Instant::now() + Duration::from_secs(4));
        }
    }

    /// Run the Couch Drawer for this presentation and act on what it reports.
    fn run_dock(&mut self) {
        if self
            .replay_title_until
            .is_some_and(|until| Instant::now() >= until)
        {
            if let Some(window) = &self.window {
                window.set_title(&self.title);
            }
            self.replay_title_until = None;
        }
        if self.video.replay_enabled() && self.replay.is_none() {
            match crate::instant_replay::Replay::start(
                true,
                &self.screenshot_dir,
                self.audio_controls.as_ref(),
            ) {
                Ok(replay) => self.replay = replay,
                Err(error) => {
                    self.video.instant_replay_override = Some(false);
                    self.replay_toast(Err(error));
                }
            }
        }
        if let Some(result) = self.replay.as_ref().and_then(|replay| replay.notice()) {
            self.replay_toast(result);
        }

        if self
            .textures
            .as_mut()
            .is_some_and(|folder| folder.poll(self.video.geometry_control.as_ref()))
        {
            self.invalidate_present_cache();
        }
        let (Some(window), Some(presenter)) = (&self.window, &mut self.presenter) else {
            return;
        };
        let size = window.inner_size();
        let scale = window.scale_factor() as f32;
        let Some(dock) = presenter.dock_mut() else {
            return;
        };
        dock.set_suspended(self.overlay.open);
        let dock_in_room = dock.in_room();
        let textures_snap = self
            .textures
            .as_mut()
            .filter(|_| dock.showing_visuals())
            .map(|folder| folder.snapshot(&self.video));
        let textures = textures_snap.as_ref().map(textures::TextureSnapshot::as_ui);
        #[cfg(not(fn64_game_linked))]
        let (engine, phase, native_elapsed, native_unavailable_note) = match &self.native {
            Some(native) if native.running => (EngineMode::LocalNativeAot, None, None, None),
            Some(native) => (
                EngineMode::InstantPlay,
                native.builds.phase_target(&native.target),
                native.builds.active_elapsed_target(&native.target),
                native.builds.unavailable_player_note(),
            ),
            None if crate::native_program::running() => {
                (EngineMode::LocalNativeAot, None, None, None)
            }
            None => (
                EngineMode::InstantPlay,
                None,
                None,
                crate::aot_manager::engine_revision()
                    .is_none()
                    .then_some(fn64_ui::couch::PORTABLE_PREVIEW_ENGINE_NOTE),
            ),
        };
        #[cfg(not(fn64_game_linked))]
        let native = phase
            .as_ref()
            .map_or(NativeStatus::Unavailable, |phase| phase.to_ui());
        #[cfg(fn64_game_linked)]
        let (engine, native, native_elapsed, native_unavailable_note) = (
            EngineMode::LocalNativeAot,
            NativeStatus::Unavailable,
            None,
            None,
        );
        #[cfg(not(fn64_game_linked))]
        let automatic_native = self
            .native
            .as_ref()
            .and_then(|native| native.builds.automatic());
        #[cfg(fn64_game_linked)]
        let automatic_native = None;
        #[cfg(not(fn64_game_linked))]
        let in_match = self.native.as_ref().is_some_and(|native| native.in_match);
        #[cfg(fn64_game_linked)]
        let in_match = false;
        let in_match = in_match || self.netplay_active;
        #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
        let recording_active = self.recording.strong_count() != 0;
        #[cfg(any(not(feature = "play-recording"), fn64_game_linked))]
        let recording_active = false;
        let save_bindings =
            resolve_save_state_bindings(&self.config, recording_active, self.video.replay_enabled());
        let predicted_raster = Some(crate::zoom_fill::predicted_raster_size(
            self.staged_source_size,
            self.video.effective_scale(),
        ));
        let auto_scale_capped = self.video.is_auto_resolution()
            && self
                .auto_scale
                .current()
                .is_some_and(|decision| decision.capped_by_raster_budget);
        let negotiated_present_mode = presenter.negotiated_present_mode();
        let max_frame_latency = presenter.desired_maximum_frame_latency();
        let supported_present_modes = presenter.supported_present_modes();
        let audio_underrun_events = self
            .audio_controls
            .as_ref()
            .map(fn64_audio::AudioPresentationControls::underrun_events);
        let rs = self.config.effective_right_stick();
        let mr = self.config.effective_mouse_routing();
        let ff_blocked = if dock_in_room {
            crate::emulation_session::FastForwardBlockReason::Netplay.reason_text()
        } else {
            self.session
                .as_ref()
                .and_then(|s| s.fast_forward().block_reason().reason_text())
        };
        let ff_active = self
            .session
            .as_ref()
            .is_some_and(|s| s.fast_forward().is_active());
        let ptt_key_label = self.config.ptt_key_label();
        let ptt_gamepad_label = self.config.ptt_gamepad_label();
        let ptt_listening_keyboard = self.ptt.remap_mode == Some(false);
        let ptt_listening_gamepad = self.ptt.remap_mode == Some(true);
        let controls = ControlsState {
            per_game_profile: self.config.has_active_game_profile(),
            can_use_per_game: self.config.active_game_id().is_some(),
            right_stick_threshold: rs.threshold,
            right_stick_hysteresis: rs.hysteresis,
            right_stick_invert_x: rs.invert_x,
            right_stick_invert_y: rs.invert_y,
            mouse_mode: match mr.target {
                crate::input_map::MouseRoutingTarget::Off => MouseRouteMode::Off,
                crate::input_map::MouseRoutingTarget::CButtons => MouseRouteMode::CButtons,
                crate::input_map::MouseRoutingTarget::AnalogStick => MouseRouteMode::AnalogStick,
            },
            mouse_sensitivity: mr.sensitivity,
            mouse_invert_x: mr.invert_x,
            mouse_invert_y: mr.invert_y,
            mouse_captured: self.mouse_capture.is_captured(),
            fast_forward_hotkey: key_to_fast_forward_hotkey(self.config.fast_forward_key),
            fast_forward_active: ff_active,
            fast_forward_blocked: ff_blocked,
            ptt_key_label: ptt_key_label.as_str(),
            ptt_gamepad_label,
            ptt_listening_keyboard,
            ptt_listening_gamepad,
        };
        let port_reports = self.gamepads.port_hardware_reports(Instant::now());
        let ui_ports = std::array::from_fn(|i| {
            let r = &port_reports[i];
            PortAccessoryStatus {
                port: r.port,
                device_name: r.device_name.as_deref(),
                gamepad_connected: r.gamepad_connected,
                guest_connected: r.guest_connected,
                guest_motor_active: r.guest_motor_active,
                host_haptics: match r.host_haptic_support {
                    crate::gamepad::HostHapticSupport::NoGamepad => PortHapticCapability::NoGamepad,
                    crate::gamepad::HostHapticSupport::Supported => PortHapticCapability::Supported,
                    crate::gamepad::HostHapticSupport::Unsupported => {
                        PortHapticCapability::Unsupported
                    }
                    crate::gamepad::HostHapticSupport::Failed => PortHapticCapability::Failed,
                },
                test_rumble_active: r.test_rumble_active,
            }
        });
        let pak_items: Vec<PakBackupItem<'_>> = self
            .pak_backups
            .iter()
            .map(|entry| PakBackupItem {
                file_name: entry.file_name.as_str(),
                label: entry.label.as_str(),
                size_kib: entry.size_bytes.div_ceil(1024) as u32,
            })
            .collect();
        let p1_locked_reason = if in_match || dock_in_room {
            Some("Leave the online match to change Port 1 accessories.")
        } else if recording_active {
            Some("Port 1 accessory changes are disabled while recording.")
        } else if self.video.rom_sha.is_none() {
            Some("Per-game accessory settings need a ROM identity.")
        } else {
            None
        };
        let accessories = AccessoriesState {
            ports: ui_ports,
            active_p1: to_ui_p1_accessory(self.active_p1_accessory),
            saved_p1: to_ui_p1_accessory(self.saved_p1_accessory),
            p1_restart_required: self.saved_p1_accessory != self.active_p1_accessory,
            p1_locked_reason,
            pak_backups: &pak_items,
            pak_status: self.pak_backup_status.as_deref(),
            pak_restore_busy: self.pak_restore_busy,
        };
        let active_glyph_set = self.input_device.active_glyph_set();
        let enhancements = self.video.enhancements_state(in_match);
        let selected_port = self.selected_controller_port.min(3);
        let pad_preview_owned = self
            .gamepads
            .live_pad_preview_for_port(&self.config, selected_port);
        let active_preset = self.config.effective_controller_preset();
        let prefer_gamepad = selected_port > 0
            || (pad_preview_owned.connected && active_preset != ControllerPreset::Keyboard);
        let binding_labels_owned = crate::input_presets::build_binding_labels_for_port(
            &self.config,
            selected_port,
            prefer_gamepad,
        );
        let binding_refs: [(fn64_ui::N64Button, &str); 14] = std::array::from_fn(|i| {
            (binding_labels_owned[i].0, binding_labels_owned[i].1.as_str())
        });
        let remap_listening = self.remap_capture.listening_state(Instant::now());
        let controller_studio = ControllerStudioState {
            selected_port: (selected_port + 1) as u8,
            pad_preview: pad_preview_owned.as_ui(),
            active_preset,
            deadzone_percent: self.config.effective_deadzone_percent(),
            calibration: self.gamepads.sticks.studio_state(),
            has_custom_calibration: self.gamepads.sticks.has_custom_calibration(),
            remap_listening,
            bindings: &binding_refs,
            rumble_enabled: self.config.effective_rumble_enabled(),
            ptt_key_label: ptt_key_label.as_str(),
            ptt_gamepad_label,
            ptt_listening_keyboard,
            ptt_listening_gamepad,
            glyph_set: active_glyph_set,
        };
        let cheat_items: Vec<fn64_ui::couch::CheatRuleItem<'_>> = self
            .offline_cheats
            .entries
            .iter()
            .map(|entry| fn64_ui::couch::CheatRuleItem {
                label: entry.label.as_str(),
                enabled: entry.enabled,
                line_count: entry.lines.len(),
            })
            .collect();
        let offline_cheats_state = (!in_match && !dock_in_room && self.video.rom_sha.is_some())
            .then(|| fn64_ui::couch::OfflineCheatsState {
                entries: &cheat_items,
                status: self.cheats_status.as_ref().map(|(s, _)| s.as_str()),
                status_is_error: self.cheats_status.as_ref().is_some_and(|(_, err)| *err),
                restart_required: self.cheats_restart_required,
                cheats_path: None,
            });
        let save_chip_choice = self.video.rom_sha.is_some().then_some(self.saved_save_chip);
        let save_chip_restart_required = self.saved_save_chip != self.initial_save_chip;
        let auto_save_unavail = self.save_states.auto_save_unavailable_reason();
        let auto_save_slot = self.save_states.auto_save();
        let now_wall = std::time::SystemTime::now();
        let auto_save_text = auto_save_slot.as_ref().map(|info| {
            (
                crate::save_states::age(info.saved_at, now_wall),
                crate::save_preview::format_absolute_utc(info.saved_at),
                info.play_time_secs
                    .map(crate::save_preview::format_play_time),
            )
        });
        let auto_save_card = if let Some(reason) = auto_save_unavail.as_deref() {
            SlotCardState::Unavailable { reason }
        } else if let (Some(info), Some((rel, abs, play_time))) =
            (auto_save_slot.as_ref(), auto_save_text.as_ref())
        {
            SlotCardState::Filled {
                thumbnail: info
                    .thumbnail
                    .as_ref()
                    .map(crate::save_preview::Thumbnail::as_ui),
                relative_time: rel.as_str(),
                absolute_time: abs.as_str(),
                play_time: play_time.as_deref(),
                loadable: info.loadable,
            }
        } else {
            SlotCardState::Empty
        };
        let backend_label = presenter.backend_label();
        let quick_chat_key_label = self.config.quick_chat_key_label();
        let (commands, repaint) = presenter.run_dock(
            (size.width.max(1), size.height.max(1)),
            scale,
            &DockHost {
                game_title: Some(&self.title),
                diagnostics: self.overlay.diagnostics.status(),
                engine,
                native,
                native_elapsed,
                native_unavailable_note,
                automatic_native,
                in_match,
                video: &self.video,
                presets: &self.presets,
                textures,
                port_mask: self.gamepads.connected_port_mask(),
                save_chip: Some(&self.save_chip),
                save_states: &self.save_states,
                state_slot: self.state_slot,
                save_bindings: save_bindings.as_ui(),
                timing_sample: self.staged_timing_sample,
                actual_scale: self.staged_render_scale,
                scale_fallback: self.staged_scale_fallback,
                predicted_raster,
                auto_scale_capped,
                hd_coverage: self
                    .staged_hd_coverage
                    .map(crate::geometry_playback::HdCoverageSnapshot::as_ui),
                latency_preset: self.audio.effective_latency_preset(),
                game_audio: self
                    .audio_controls
                    .as_ref()
                    .map(|_| fn64_ui::couch::GameAudio {
                        volume_percent: (self.audio.master_volume.clamp(0.0, 1.0) * 100.0).round()
                            as u8,
                        muted: self.audio.muted,
                    }),
                audio_underrun_events,
                negotiated_present_mode,
                max_frame_latency,
                supported_present_modes: &supported_present_modes,
                controls: Some(controls),
                accessories: Some(accessories),
                smooth_motion: Some(self.motion.drawer_state(&self.video)),
                enhancements: Some(enhancements),
                controller_studio: Some(controller_studio),
                auto_save_enabled: self.auto_save_screenshot.auto_save_enabled(),
                auto_save_card: Some(auto_save_card),
                auto_save_unloadable_reason: auto_save_slot
                    .as_ref()
                    .and_then(|info| info.unloadable_reason),
                save_chip_choice,
                save_chip_restart_required,
                offline_cheats: offline_cheats_state,
                glyph_set: active_glyph_set,
                graphics_backend: Some(backend_label),
                standalone_mode: self.standalone,
                quick_chat_key_label: quick_chat_key_label.as_deref(),
            },
        );
        if repaint {
            window.request_redraw();
        }
        self.reconcile_quick_drawer_transition();
        for command in commands {
            if matches!(command, CouchCommand::SendChat(_)) {
                self.dock_chat_keyboard_active = false;
            }
            let dock = self.presenter.as_mut().and_then(Presenter::dock_mut);
            if !dock.is_some_and(|dock| dock.send_to_room(&command)) {
                self.apply_couch_command(command);
            }
        }
    }

    fn couch_note(&mut self, text: &str) {
        if let Some(dock) = self.presenter.as_mut().and_then(Presenter::dock_mut) {
            dock.note(text);
        }
    }

    fn capture_save_thumbnail(&mut self) -> Option<crate::save_preview::Thumbnail> {
        self.staged_seq?;
        self.presenter.as_mut()?.capture_thumbnail()
    }

    fn note_input(&mut self) {
        if !self.input_seen {
            self.input_seen = true;
            self.send(EmuCommand::UserInput);
        }
    }

    fn dispatch_save_state(&mut self, slot: StateSlot) {
        let board = self.save_states.snapshot();
        let occupied = board.slots[slot.index()]
            .as_ref()
            .map(|entry| entry.saved_at);
        if board.pending_slot.is_some() || !self.overwrite.allow(slot, occupied, Instant::now()) {
            if board.pending_slot.is_none() {
                self.save_states.post(
                    format!(
                        "Slot {} is occupied. Save again within 5 seconds to overwrite.",
                        slot.label()
                    ),
                    false,
                );
            }
            return;
        }
        let thumbnail = self.capture_save_thumbnail();
        self.send(EmuCommand::SaveState { slot, thumbnail });
    }

    fn dispatch_load_state(&mut self, slot: StateSlot) {
        self.overwrite.0 = None;
        if !self.save_states.try_begin_transition(Some(slot)) {
            return;
        }
        let thumbnail = self.capture_save_thumbnail();
        self.send(EmuCommand::LoadState { slot, thumbnail });
    }

    fn dispatch_undo_load(&mut self) {
        if !self.save_states.try_begin_transition(None) {
            return;
        }
        let thumbnail = self.capture_save_thumbnail();
        self.send(EmuCommand::UndoLoad { thumbnail });
    }

    fn dispatch_redo_load(&mut self) {
        if !self.save_states.try_begin_transition(None) {
            return;
        }
        let thumbnail = self.capture_save_thumbnail();
        self.send(EmuCommand::RedoLoad { thumbnail });
    }

    fn dispatch_save_auto(&mut self) {
        if auto_save_block_reason(self.netplay_active, self.recording_active()).is_some() {
            return;
        }
        self.auto_save_screenshot.record_auto_saved(Instant::now());
        let thumbnail = self.capture_save_thumbnail();
        self.send(EmuCommand::SaveAuto { thumbnail });
    }

    fn dispatch_load_auto(&mut self) {
        if let Some(reason) = auto_save_block_reason(self.netplay_active, self.recording_active()) {
            self.save_states.post(reason.to_owned(), true);
            return;
        }
        if !self.save_states.try_begin_transition(None) {
            return;
        }
        let thumbnail = self.capture_save_thumbnail();
        self.send(EmuCommand::LoadAuto { thumbnail });
    }

    fn surface_remap_outcome(&mut self) {
        let Some(outcome) = self.remap_capture.take_outcome() else {
            return;
        };
        self.last_remap_secs = None;
        let msg = match outcome {
            RemapCaptureOutcome::BoundKey { button, code, .. } => {
                format!("Bound {} to {code:?}", button.to_ui().label())
            }
            RemapCaptureOutcome::BoundPad {
                button, pad_button, ..
            } => {
                format!("Bound {} to {pad_button:?}", button.to_ui().label())
            }
            RemapCaptureOutcome::Cancelled { button } => {
                format!("Cancelled remap for {}", button.to_ui().label())
            }
            RemapCaptureOutcome::TimedOut { button } => {
                format!("Remap timed out for {}", button.to_ui().label())
            }
        };
        self.couch_note(&msg);
    }

    fn export_diagnostics(&mut self) {
        let window = Arc::clone(self.window.as_ref().expect("export requires an open window"));
        #[cfg(not(fn64_game_linked))]
        let automatic = self
            .native
            .as_ref()
            .and_then(|native| native.builds.automatic());
        #[cfg(fn64_game_linked)]
        let automatic = None;
        self.overlay.diagnostics.start(
            self.report_dir.clone(),
            || {
                diagnostics_export::Snapshot::capture(
                    self.active_renderer,
                    self.engine,
                    automatic,
                    &self.video,
                    self.presenter.as_ref(),
                    &self.gamepads,
                )
            },
            move || window.request_redraw(),
        );
        self.request_redraw_if_visible();
    }

    fn apply_couch_command(&mut self, command: CouchCommand) {
        match command {
            CouchCommand::ExportDiagnosticZip => self.export_diagnostics(),
            CouchCommand::RomDropped(path) => {
                let dock = self.presenter.as_mut().and_then(Presenter::dock_mut);
                if dock.is_some_and(|dock| dock.in_room()) {
                    self.couch_note("Leave the match to switch games.");
                    self.request_redraw_if_visible();
                    return;
                }
                #[cfg(not(fn64_game_linked))]
                self.switch_rom(path);
                #[cfg(fn64_game_linked)]
                let _ = path;
                return;
            }
            CouchCommand::SetDrawerOpen(open) => {
                if open && self.mouse_capture.on_drawer_visibility_changed(true) {
                    self.release_mouse_capture();
                }
                if open {
                    self.set_fast_forward_held(false);
                }
                self.invalidate_present_cache();
                self.note_auto_scale_viewport(Instant::now());
                #[cfg(not(fn64_game_linked))]
                if let Some(native) = self.native.as_ref().filter(|_| open) {
                    native.builds.recheck_target_soon(&native.target);
                }
                #[cfg(fn64_game_linked)]
                let _ = open;
            }
            CouchCommand::OpenAdvancedSettings => {
                if !self.overlay.open {
                    self.overlay.toggle();
                    self.pad.clear();
                    self.set_fast_forward_held(false);
                    self.ptt.cancel_remap();
                    self.clear_live_ptt();
                    if self.mouse_capture.on_overlay_visibility_changed(true) {
                        self.release_mouse_capture();
                    }
                    self.invalidate_present_cache();
                }
            }
            CouchCommand::ReturnToLibrary => {
                if !self.census_armed {
                    self.return_to_library("return-to-library");
                }
                return;
            }
            CouchCommand::SetResolution(resolution) => {
                let resolution = match resolution {
                    InternalResolution::Original => RenderResolution::Native,
                    InternalResolution::Double => RenderResolution::Double,
                    InternalResolution::Quadruple => RenderResolution::Quadruple,
                    InternalResolution::Auto => RenderResolution::Auto,
                };
                match self.video.resolution_key().map(str::to_owned) {
                    Some(id) if self.video.geometry_control.is_some() => {
                        self.video.set_game_resolution(&id, resolution);
                        if resolution == RenderResolution::Auto {
                            self.commit_auto_scale_now();
                        }
                        self.video.save();
                        self.invalidate_present_cache();
                        if resolution != RenderResolution::Native {
                            self.couch_note(
                                "Scenes the renderer cannot rebuild stay at original size.",
                            );
                        }
                    }
                    _ => self.couch_note("Higher resolution needs the wgpu renderer."),
                }
            }
            CouchCommand::SetUiScaleMode(mode) => {
                self.video.ui_scale = mode;
                self.video.save();
            }
            CouchCommand::SetAspect(aspect) => {
                if self.netplay_active {
                    self.couch_note("Locked during online matches");
                } else if let Some(profile) = crate::widescreen::profile_id() {
                    use fn64_ui::CameraAspect;
                    let aspect = match aspect {
                        GameAspect::FourThree | GameAspect::Fill => CameraAspect::Original,
                        GameAspect::Wide16x9 => CameraAspect::Widescreen,
                        GameAspect::Ultra21x9 => CameraAspect::Ultrawide,
                    };
                    crate::overlay::apply_commands_with_lock(
                        &[fn64_ui::UiCommand::SetGameCamera {
                            profile_id: profile.to_owned(),
                            aspect,
                        }],
                        &mut self.config,
                        &mut self.video,
                        &mut self.audio,
                        self.audio_controls.as_ref(),
                        self.window_focused,
                        self.title_settings.as_mut(),
                        self.netplay_active,
                    );
                    self.invalidate_present_cache();
                } else {
                    use crate::video_config::WidescreenMode;
                    match aspect {
                        GameAspect::FourThree => {
                            self.video.zoom_fill = false;
                            self.video.set_widescreen_mode(WidescreenMode::Classic);
                        }
                        GameAspect::Wide16x9 => {
                            self.video.zoom_fill = false;
                            self.video.set_widescreen_mode(WidescreenMode::Wide16x9);
                        }
                        GameAspect::Ultra21x9 => {
                            self.video.zoom_fill = false;
                            self.video.set_widescreen_mode(WidescreenMode::Ultra21x9);
                        }
                        GameAspect::Fill => {
                            self.video.zoom_fill = true;
                            self.video.set_widescreen_mode(WidescreenMode::Classic);
                        }
                    }
                    self.video.save();
                    self.note_auto_scale_viewport(Instant::now());
                    self.invalidate_present_cache();
                }
            }
            CouchCommand::SetSoloScreenCrop(mode) => {
                self.video.set_solo_screen_crop(mode);
                self.video.save();
                self.invalidate_present_cache();
            }
            CouchCommand::ToggleSoloScreenCrop => {
                self.video.toggle_solo_screen_crop();
                self.video.save();
                self.invalidate_present_cache();
            }
            CouchCommand::SetFilter(filter) => {
                crate::couch_dock::apply_filter(&mut self.video, filter);
                self.video.save();
                self.invalidate_present_cache();
            }
            CouchCommand::SetMsaa(mode) => {
                let msaa = match mode {
                    fn64_ui::MsaaMode::Off => crate::video_config::MsaaMode::Off,
                    fn64_ui::MsaaMode::X4 => crate::video_config::MsaaMode::X4,
                };
                self.video.set_msaa(msaa);
                self.video.save();
                self.invalidate_present_cache();
            }
            CouchCommand::SetInstantReplay(enabled) => {
                self.video.instant_replay_override = None;
                self.video.instant_replay = enabled;
                if !enabled {
                    self.replay = None;
                }
                self.video.save();
            }
            CouchCommand::SaveInstantReplay => {
                let result = self
                    .replay
                    .as_ref()
                    .ok_or_else(|| "Replay is not ready".to_owned())
                    .and_then(|replay| replay.request());
                if let Err(error) = result {
                    self.replay_toast(Err(error));
                }
            }
            CouchCommand::SetVsync(enabled) => {
                let supports_immediate = self.presenter.as_ref().is_some_and(|px| {
                    px.supported_present_modes()
                        .contains(&crate::present::NegotiatedPresentMode::Immediate)
                });
                if supports_immediate {
                    let pref = if enabled {
                        crate::video_config::PresentModePreference::Auto
                    } else {
                        crate::video_config::PresentModePreference::Immediate
                    };
                    self.video.set_present_mode(pref);
                    self.video.save();
                    if let Some(px) = self.presenter.as_mut() {
                        px.set_latency_policy(self.audio.effective_latency_preset(), pref);
                    }
                    self.invalidate_present_cache();
                } else {
                    self.couch_note("V-Sync stays on in this build.");
                }
            }
            CouchCommand::SetSmoothMotion(enabled) => {
                if self.netplay_active {
                    self.couch_note("Locked during online matches");
                    return;
                }
                let mode = if enabled {
                    crate::video_config::MotionInterpolation::Guarded3d
                } else {
                    crate::video_config::MotionInterpolation::Off
                };
                self.video.set_motion_interpolation(mode);
                self.video.save();
                self.invalidate_present_cache();
                self.request_redraw_if_visible();
            }
            CouchCommand::GameAudio(change) => {
                crate::overlay::apply_commands_with_lock(
                    &[change.into()],
                    &mut self.config,
                    &mut self.video,
                    &mut self.audio,
                    self.audio_controls.as_ref(),
                    self.window_focused,
                    self.title_settings.as_mut(),
                    self.netplay_active,
                );
            }
            CouchCommand::SetMuteOnUnfocus(on) => {
                self.audio.mute_on_unfocus = on;
                self.audio.save();
            }
            CouchCommand::SetLatencyPreset(preset) => {
                let effective_preset = apply_latency_preset_choice(
                    &mut self.audio,
                    self.audio_controls.as_ref(),
                    self.window_focused,
                    preset,
                );
                if let Some(px) = self.presenter.as_mut() {
                    px.set_latency_policy(effective_preset, self.video.effective_present_mode());
                }
                self.invalidate_present_cache();
            }
            CouchCommand::SetPresentMode(mode) => {
                let pref = match mode {
                    fn64_ui::couch::PresentModeOption::Auto => {
                        crate::video_config::PresentModePreference::Auto
                    }
                    fn64_ui::couch::PresentModeOption::Fifo => {
                        crate::video_config::PresentModePreference::Fifo
                    }
                    fn64_ui::couch::PresentModeOption::Mailbox => {
                        crate::video_config::PresentModePreference::Mailbox
                    }
                    fn64_ui::couch::PresentModeOption::FifoRelaxed => {
                        crate::video_config::PresentModePreference::FifoRelaxed
                    }
                    fn64_ui::couch::PresentModeOption::Immediate => {
                        crate::video_config::PresentModePreference::Immediate
                    }
                };
                self.video.set_present_mode(pref);
                self.video.save();
                if let Some(px) = self.presenter.as_mut() {
                    px.set_latency_policy(self.audio.effective_latency_preset(), pref);
                }
                self.invalidate_present_cache();
            }
            CouchCommand::CopyRoomLink | CouchCommand::InvitePort { .. } => {
                let dock = self.presenter.as_mut().and_then(Presenter::dock_mut);
                let text = match dock.and_then(|dock| dock.invite()) {
                    Some(link) => match crate::clipboard::copy(&link) {
                        Ok(()) => "Room link copied.".to_owned(),
                        Err(error) => format!("Cannot copy the room link: {error}"),
                    },
                    None => "Start from the home screen to play online.".to_owned(),
                };
                self.couch_note(&text);
            }
            CouchCommand::Texture(action) => {
                if let (Some(folder), Some(window)) = (&mut self.textures, &self.window) {
                    let window = Arc::downgrade(window);
                    let invalidate =
                        folder.start(action, self.video.geometry_control.clone(), move || {
                            if let Some(window) = window.upgrade() {
                                window.request_redraw();
                            }
                        });
                    if invalidate {
                        self.invalidate_present_cache();
                    }
                    self.request_redraw_if_visible();
                }
            }
            CouchCommand::ApplyPreset(preset) => {
                let vp = self.current_game_viewport();
                apply_visual_preset_choice(
                    &mut self.presets,
                    &mut self.video,
                    &mut self.auto_scale,
                    vp,
                    self.staged_source_size,
                    Some(preset),
                );
                self.invalidate_present_cache();
            }
            CouchCommand::RestorePreset => {
                let vp = self.current_game_viewport();
                apply_visual_preset_choice(
                    &mut self.presets,
                    &mut self.video,
                    &mut self.auto_scale,
                    vp,
                    self.staged_source_size,
                    None,
                );
                self.invalidate_present_cache();
            }
            #[cfg(not(fn64_game_linked))]
            CouchCommand::SetEngineMode(mode) => self.choose_engine(mode),
            #[cfg(fn64_game_linked)]
            CouchCommand::SetEngineMode(_) => {
                self.couch_note("This build is linked to one engine.");
            }
            #[cfg(not(fn64_game_linked))]
            CouchCommand::SetAutomaticNative(on) => self.set_automatic_native(on),
            #[cfg(fn64_game_linked)]
            CouchCommand::SetAutomaticNative(_) => return,
            CouchCommand::SelectStateSlot(slot) => self.state_slot = slot,
            CouchCommand::SaveState(slot) => self.dispatch_save_state(slot),
            CouchCommand::LoadState(slot) => self.dispatch_load_state(slot),
            CouchCommand::UndoLoad => self.dispatch_undo_load(),
            CouchCommand::RedoLoad => self.dispatch_redo_load(),
            CouchCommand::ExportStandaloneApp => {
                self.couch_note("Standalone export is not available yet.");
            }
            CouchCommand::SetPerGameInputProfile(enabled) => {
                if enabled {
                    self.config.enable_active_game_profile();
                } else {
                    self.config.reset_active_game_profile();
                }
                self.config.save();
                self.reconcile_mouse_capture();
            }
            CouchCommand::SetRightStickThresholdPercent(pct) => {
                let mut rs = self.config.effective_right_stick();
                rs.threshold = f32::from(pct) / 100.0;
                self.config.set_right_stick(rs);
                self.config.save();
            }
            CouchCommand::SetRightStickHysteresisPercent(pct) => {
                let mut rs = self.config.effective_right_stick();
                rs.hysteresis = f32::from(pct) / 100.0;
                self.config.set_right_stick(rs);
                self.config.save();
            }
            CouchCommand::SetRightStickInvertX(inv) => {
                let mut rs = self.config.effective_right_stick();
                rs.invert_x = inv;
                self.config.set_right_stick(rs);
                self.config.save();
            }
            CouchCommand::SetRightStickInvertY(inv) => {
                let mut rs = self.config.effective_right_stick();
                rs.invert_y = inv;
                self.config.set_right_stick(rs);
                self.config.save();
            }
            CouchCommand::SetMouseRouteMode(mode) => {
                let mut mr = self.config.effective_mouse_routing();
                mr.target = match mode {
                    MouseRouteMode::Off => crate::input_map::MouseRoutingTarget::Off,
                    MouseRouteMode::CButtons => crate::input_map::MouseRoutingTarget::CButtons,
                    MouseRouteMode::AnalogStick => crate::input_map::MouseRoutingTarget::AnalogStick,
                };
                self.config.set_mouse_routing(mr);
                self.config.save();
                self.reconcile_mouse_capture();
            }
            CouchCommand::SetMouseSensitivityPercent(pct) => {
                let mut mr = self.config.effective_mouse_routing();
                mr.sensitivity = f32::from(pct) / 100.0;
                self.config.set_mouse_routing(mr);
                self.config.save();
            }
            CouchCommand::SetMouseInvertX(inv) => {
                let mut mr = self.config.effective_mouse_routing();
                mr.invert_x = inv;
                self.config.set_mouse_routing(mr);
                self.config.save();
            }
            CouchCommand::SetMouseInvertY(inv) => {
                let mut mr = self.config.effective_mouse_routing();
                mr.invert_y = inv;
                self.config.set_mouse_routing(mr);
                self.config.save();
            }
            CouchCommand::SetFastForwardHotkey(hotkey) => {
                self.set_fast_forward_held(false);
                self.config.fast_forward_key = fast_forward_hotkey_to_key(hotkey);
                self.config.save();
            }
            CouchCommand::TestPortRumble { port } => {
                if let Some(index) = port.checked_sub(1).map(usize::from) {
                    let outcome = self.gamepads.trigger_rumble_test(index, Instant::now());
                    self.couch_note(&outcome.message(port));
                }
            }
            CouchCommand::SetP1Accessory(choice) => {
                if self.mod_profile_pinned {
                    self.couch_note(
                        "Profile title settings are frozen by the active mod profile until relaunch.",
                    );
                    return;
                }
                let accessory = from_ui_p1_accessory(choice);
                let Some(sha) = self.video.rom_sha.clone() else {
                    self.couch_note("Port 1 accessory choice requires a ROM identity.");
                    return;
                };
                match crate::cartridge_accessories::save_p1_accessory(
                    self.config_dir_override.as_deref(),
                    &sha,
                    accessory,
                ) {
                    Ok(()) => {
                        self.saved_p1_accessory = accessory;
                        if let Some(ts) = self.title_settings.as_mut() {
                            ts.set_and_apply(
                                "controller-pak",
                                fn64_ui::SettingValue::Bool(
                                    accessory
                                        == crate::cartridge_accessories::PortOneAccessory::ControllerPak,
                                ),
                                &mut self.video,
                                false,
                            );
                        }
                        if accessory != self.active_p1_accessory {
                            self.couch_note(&format!(
                                "Saved Port 1 accessory ({}). Restart to apply.",
                                accessory.label()
                            ));
                        }
                    }
                    Err(err) => {
                        self.couch_note(&format!("Cannot save Port 1 accessory: {err}"));
                    }
                }
            }
            CouchCommand::RestartForAccessory => {
                self.restart("restart-accessory", None);
            }
            CouchCommand::RefreshPakBackups => {
                self.refresh_pak_backups();
            }
            CouchCommand::RestorePakBackup { file_name } => {
                let Some(sha) = self.video.rom_sha.clone() else {
                    self.pak_backup_status = Some("No ROM identity for backup restore.".to_owned());
                    return;
                };
                let mounted = self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.accessories().is_pak_mounted());
                if mounted {
                    if let Some(session) = &self.session {
                        self.pak_restore_busy = true;
                        self.pak_backup_status = Some(format!("Restoring {file_name}…"));
                        session.accessories().request_pak_restore(file_name);
                        self.invalidate_present_cache();
                    }
                } else {
                    let paths = crate::profile_paths::ProfilePaths::from_config_override(
                        self.config_dir_override.as_deref(),
                    );
                    match crate::controller_pak::restore_backup_offline(
                        paths.saves_dir(),
                        &sha,
                        &file_name,
                    ) {
                        Ok(_) => {
                            self.refresh_pak_backups();
                            let msg = format!(
                                "Restored {file_name}. Select Controller Pak and restart to use it."
                            );
                            self.pak_backup_status = Some(msg.clone());
                            self.save_states.post(msg, false);
                        }
                        Err(err) => {
                            let msg = format!("Controller Pak restore failed: {err}");
                            self.pak_backup_status = Some(msg.clone());
                            self.save_states.post(msg, true);
                        }
                    }
                }
            }
            CouchCommand::CaptureScreenshot => {
                self.save_screenshot();
            }
            CouchCommand::SetAutoSaveEnabled(enabled) => {
                self.auto_save_screenshot.set_auto_save_enabled(enabled);
                self.save_states.set_auto_save_enabled(enabled);
                if self.config.persist {
                    let paths = crate::profile_paths::ProfilePaths::from_config_override(
                        self.config_dir_override.as_deref(),
                    );
                    if let Err(err) = crate::profile_state::ProfileState::new(&paths, None)
                        .set_auto_save_on_exit(enabled)
                    {
                        self.couch_note(&format!("Cannot save auto-save setting: {err}"));
                    }
                }
                self.invalidate_present_cache();
            }
            CouchCommand::LoadAutoSave => {
                self.dispatch_load_auto();
            }
            cmd @ (CouchCommand::SelectControllerPreset(_)
            | CouchCommand::BeginButtonRemap(_)
            | CouchCommand::CancelButtonRemap
            | CouchCommand::BeginStickCalibration
            | CouchCommand::ResetStickCalibration
            | CouchCommand::SetStickDeadzonePercent(_)
            | CouchCommand::SetRumbleEnabled(_)
            | CouchCommand::SetControlScope(_)
            | CouchCommand::SetControllerProfileOverride { .. }
            | CouchCommand::SelectControlPresetById(_)
            | CouchCommand::SwapPhysicalPadButton { .. }
            | CouchCommand::UseGlobalControlsForGame
            | CouchCommand::KeepControlsForGameOnly
            | CouchCommand::KeepControlsForEveryGame
            | CouchCommand::UndoControlsDraft
            | CouchCommand::SaveCustomControlPreset { .. }
            | CouchCommand::DuplicateControlPreset { .. }
            | CouchCommand::RenameCustomControlPreset { .. }
            | CouchCommand::DeleteCustomControlPreset { .. }
            | CouchCommand::ResetControlsToDefault
            | CouchCommand::ClearButtonBinding { .. }
            | CouchCommand::BeginKeyRemap(_)
            | CouchCommand::BeginStickKeyRemap(_)
            | CouchCommand::ClearStickKeyBinding(_)) => {
                if matches!(
                    cmd,
                    CouchCommand::CancelButtonRemap | CouchCommand::BeginButtonRemap(_)
                ) {
                    self.ptt.cancel_remap();
                }
                let selected_port = self.selected_controller_port.min(3);
                let prefer_gamepad = selected_port > 0
                    || (self.gamepads.p1_family() != fn64_ui::couch::ControllerFamily::Unknown
                        && self.config.effective_controller_preset() != ControllerPreset::Keyboard);
                let note = apply_controller_studio_command_for_port(
                    &cmd,
                    selected_port,
                    &mut self.config,
                    &mut self.gamepads,
                    &mut self.remap_capture,
                    prefer_gamepad,
                    Instant::now(),
                );
                if matches!(cmd, CouchCommand::SelectControllerPreset(_)) {
                    self.reconcile_mouse_capture();
                }
                if matches!(cmd, CouchCommand::CancelButtonRemap) {
                    self.surface_remap_outcome();
                } else if let Some(msg) = note {
                    self.couch_note(msg);
                }
                self.invalidate_present_cache();
            }
            CouchCommand::SelectControllerPort(port) => {
                if (1..=4).contains(&port) {
                    self.selected_controller_port = usize::from(port - 1);
                    self.remap_capture.cancel();
                    self.invalidate_present_cache();
                }
            }
            CouchCommand::BeginPttRemap { gamepad } => {
                let _ = self.remap_capture.cancel();
                self.ptt.remap_mode = Some(gamepad);
                self.clear_live_ptt();
                self.invalidate_present_cache();
            }
            CouchCommand::ClearPttBinding { gamepad } => {
                self.ptt.cancel_remap();
                if gamepad {
                    self.config.ptt_gamepad_button = None;
                    self.ptt.pad_held = false;
                } else {
                    self.config.ptt_key = None;
                    self.ptt.key_held = false;
                }
                self.sync_live_ptt();
                self.config.save();
                self.couch_note("Cleared Push-to-Talk binding.");
                self.invalidate_present_cache();
            }
            CouchCommand::ShowSaveFiles { .. } => {
                let paths = crate::profile_paths::ProfilePaths::from_config_override(
                    self.config_dir_override.as_deref(),
                );
                match crate::save_file::open_folder_in_os(paths.saves_dir()) {
                    Ok(_) => self.couch_note("Opened save files folder."),
                    Err(err) => self.couch_note(&err),
                }
            }
            CouchCommand::ExportBatterySave => {
                let Some(sha) = self.video.rom_sha.clone() else {
                    self.couch_note("Battery save export requires a ROM identity.");
                    return;
                };
                let paths = crate::profile_paths::ProfilePaths::from_config_override(
                    self.config_dir_override.as_deref(),
                );
                let src = crate::save_file::save_path_for_sha(paths.saves_dir(), &sha);
                if !src.is_file() {
                    self.couch_note("No battery save file exists yet for this game.");
                    return;
                }
                let suggested = format!("{}.sav", sanitize_save_filename(&self.title));
                match pick_battery_save_export_path(&suggested) {
                    Ok(Some(dst)) => match std::fs::read(&src)
                        .and_then(|bytes| crate::save_file::write_atomic(&dst, &bytes))
                    {
                        Ok(()) => self.couch_note("Exported battery save."),
                        Err(err) => self.couch_note(&format!("Battery save export failed: {err}")),
                    },
                    Ok(None) => {}
                    Err(err) => self.couch_note(&err),
                }
            }
            CouchCommand::SetGameSaveChip { chip, .. } => {
                if self.netplay_active
                    || self
                        .presenter
                        .as_ref()
                        .and_then(Presenter::dock)
                        .is_some_and(CouchDock::in_room)
                {
                    self.couch_note("Leave the online match to change the save chip.");
                    return;
                }
                let Some(sha) = self.video.rom_sha.clone() else {
                    self.couch_note("Save chip override requires a ROM identity.");
                    return;
                };
                match crate::video_config::save_game_save_type(
                    self.config_dir_override.as_deref(),
                    &sha,
                    chip,
                ) {
                    Ok(()) => {
                        self.saved_save_chip = chip;
                        self.couch_note(&format!(
                            "Saved save chip ({}). Restart to apply.",
                            chip.label()
                        ));
                        self.invalidate_present_cache();
                    }
                    Err(err) => self.couch_note(&format!("Cannot save chip setting: {err}")),
                }
            }
            CouchCommand::AddOfflineCheatBlock { source, .. } => {
                if self.netplay_active
                    || self
                        .presenter
                        .as_ref()
                        .and_then(Presenter::dock)
                        .is_some_and(CouchDock::in_room)
                {
                    self.couch_note("Offline cheats are disabled in online rooms.");
                    return;
                }
                let Some(sha) = self.video.rom_sha.clone() else {
                    self.cheats_status =
                        Some(("ROM identity required for offline cheats.".into(), true));
                    return;
                };
                let paths = crate::profile_paths::ProfilePaths::from_config_override(
                    self.config_dir_override.as_deref(),
                );
                match self.offline_cheats.add_block(&source) {
                    Ok(added) => match self
                        .offline_cheats
                        .save_to_file(&paths.offline_cheats_file(&sha))
                    {
                        Ok(()) => {
                            self.cheats_restart_required = true;
                            self.cheats_status = Some((
                                format!(
                                    "Saved {added} offline cheat{}.",
                                    if added == 1 { "" } else { "s" }
                                ),
                                false,
                            ));
                        }
                        Err(err) => {
                            self.cheats_status =
                                Some((format!("Cannot write offline cheats: {err}"), true));
                        }
                    },
                    Err(err) => {
                        self.cheats_status = Some((format!("Invalid GameShark code: {err}"), true));
                    }
                }
                self.invalidate_present_cache();
            }
            CouchCommand::ToggleOfflineCheat { label, enabled, .. } => {
                if self.netplay_active
                    || self
                        .presenter
                        .as_ref()
                        .and_then(Presenter::dock)
                        .is_some_and(CouchDock::in_room)
                {
                    return;
                }
                if let Some(sha) = self.video.rom_sha.clone() {
                    match self.offline_cheats.set_enabled(&label, enabled) {
                        Ok(true) => {
                            let paths = crate::profile_paths::ProfilePaths::from_config_override(
                                self.config_dir_override.as_deref(),
                            );
                            match self
                                .offline_cheats
                                .save_to_file(&paths.offline_cheats_file(&sha))
                            {
                                Ok(()) => {
                                    self.cheats_restart_required = true;
                                    self.cheats_status = Some((
                                        format!(
                                            "{} '{}'.",
                                            if enabled { "Enabled" } else { "Disabled" },
                                            label
                                        ),
                                        false,
                                    ));
                                }
                                Err(err) => {
                                    self.cheats_status = Some((
                                        format!("Cannot write offline cheats: {err}"),
                                        true,
                                    ));
                                }
                            }
                            self.invalidate_present_cache();
                        }
                        Ok(false) => {}
                        Err(err) => {
                            self.cheats_status =
                                Some((format!("Invalid GameShark code: {err}"), true));
                            self.invalidate_present_cache();
                        }
                    }
                }
            }
            CouchCommand::RemoveOfflineCheat { label, .. } => {
                if self.netplay_active
                    || self
                        .presenter
                        .as_ref()
                        .and_then(Presenter::dock)
                        .is_some_and(CouchDock::in_room)
                {
                    return;
                }
                if let Some(sha) = self.video.rom_sha.clone() {
                    if self.offline_cheats.remove(&label) {
                        let paths = crate::profile_paths::ProfilePaths::from_config_override(
                            self.config_dir_override.as_deref(),
                        );
                        match self
                            .offline_cheats
                            .save_to_file(&paths.offline_cheats_file(&sha))
                        {
                            Ok(()) => {
                                self.cheats_restart_required = true;
                                self.cheats_status = Some((format!("Removed '{label}'."), false));
                            }
                            Err(err) => {
                                self.cheats_status =
                                    Some((format!("Cannot write offline cheats: {err}"), true));
                            }
                        }
                        self.invalidate_present_cache();
                    }
                }
            }
            CouchCommand::ClearOfflineCheats { .. } => {
                if self.netplay_active
                    || self
                        .presenter
                        .as_ref()
                        .and_then(Presenter::dock)
                        .is_some_and(CouchDock::in_room)
                {
                    return;
                }
                if let Some(sha) = self.video.rom_sha.clone() {
                    self.offline_cheats.clear();
                    let paths = crate::profile_paths::ProfilePaths::from_config_override(
                        self.config_dir_override.as_deref(),
                    );
                    match self
                        .offline_cheats
                        .save_to_file(&paths.offline_cheats_file(&sha))
                    {
                        Ok(()) => {
                            self.cheats_restart_required = true;
                            self.cheats_status = Some(("Cleared offline cheats.".into(), false));
                        }
                        Err(err) => {
                            self.cheats_status =
                                Some((format!("Cannot clear offline cheats: {err}"), true));
                        }
                    }
                    self.invalidate_present_cache();
                }
            }
            CouchCommand::CloseGameSettings | CouchCommand::BootToSaveManager { .. } => return,
            CouchCommand::SetHudSpriteUpscale(mode) => {
                if self.video.geometry_control.is_some() {
                    self.video.set_hud_upscale(mode);
                    self.video.save();
                    self.invalidate_present_cache();
                } else {
                    self.couch_note("2D HUD & sprite upscaling requires the wgpu renderer.");
                }
            }
            CouchCommand::SetAnisotropic16x(enabled) => {
                use crate::video_config::AnisotropicFiltering;
                self.video.set_anisotropic_filtering(if enabled {
                    AnisotropicFiltering::X16
                } else {
                    AnisotropicFiltering::Off
                });
                self.video.save();
                self.invalidate_present_cache();
            }
            CouchCommand::SetDeband32Bit(enabled) => {
                use crate::video_config::Color32BitMode;
                self.video.set_color_32bit(if enabled {
                    Color32BitMode::On
                } else {
                    Color32BitMode::Off
                });
                self.video.save();
                self.invalidate_present_cache();
            }
            CouchCommand::SetFloatPrecision(enabled) => {
                use crate::video_config::GeometryPrecision;
                self.video.set_geometry_precision(if enabled {
                    GeometryPrecision::HighPrecision
                } else {
                    GeometryPrecision::Standard
                });
                self.video.save();
                self.invalidate_present_cache();
            }
            CouchCommand::SetRemasterLighting(enabled) => {
                use crate::video_config::RemasterLightingMode;
                self.video.set_remaster_lighting(if enabled {
                    RemasterLightingMode::Subtle
                } else {
                    RemasterLightingMode::Off
                });
                self.video.save();
                self.invalidate_present_cache();
            }
            // In-room voice commands route via `dock.send_to_room` to the home
            // window's `RoomClient` voice host before reaching this match; the
            // remaining arms below apply only outside an online room or in the
            // home view.
            CouchCommand::SetMuted(_)
            | CouchCommand::SetDeafened(_)
            | CouchCommand::SetPushToTalk(_)
            | CouchCommand::SetVoiceMode(_)
            | CouchCommand::SetPeerChatMuted { .. }
            | CouchCommand::KickPeer { .. }
            | CouchCommand::BanPeer { .. }
            | CouchCommand::SetPeerVoiceMuted { .. }
            | CouchCommand::SetPeerVoiceVolumePercent { .. }
            | CouchCommand::SetVoiceInputDevice(_)
            | CouchCommand::RefreshVoiceInputDevices
            | CouchCommand::Profile(_)
            | CouchCommand::SetAutoFetchArt(_)
            | CouchCommand::OpenRomDialog
            | CouchCommand::PathDropped(_)
            | CouchCommand::CancelLaunch
            | CouchCommand::RetryLaunch
            | CouchCommand::PlayOnDynamic
            | CouchCommand::CompileNative { .. }
            | CouchCommand::StopNative { .. }
            | CouchCommand::ChooseEngine { .. }
            | CouchCommand::CompileAllNative
            | CouchCommand::BuildQueueMoveTop { .. }
            | CouchCommand::BuildQueueMoveUp { .. }
            | CouchCommand::BuildQueueMoveDown { .. }
            | CouchCommand::CancelAllNativeBuilds
            | CouchCommand::SetBuildConcurrency(_)
            | CouchCommand::SetPlayWhileBuilding(_)
            | CouchCommand::RetryNativeBuild { .. }
            | CouchCommand::StartNativeSpeedInstall
            | CouchCommand::CancelNativeSpeedInstall
            | CouchCommand::InstallAppleCommandLineTools
            | CouchCommand::RecheckNativeSetup
            | CouchCommand::ToggleFavorite { .. }
            | CouchCommand::ChooseCustomCover { .. }
            | CouchCommand::ClearCustomCover { .. }
            | CouchCommand::RepairMissingRom { .. }
            | CouchCommand::AddLibraryFolder
            | CouchCommand::RemoveLibraryFolder(_)
            | CouchCommand::RunInvitePreflight { .. }
            | CouchCommand::ConfirmJoinAfterPreflight { .. }
            | CouchCommand::Play { .. }
            | CouchCommand::ColdBoot { .. }
            | CouchCommand::ManageSaves { .. }
            | CouchCommand::PlayDynamic { .. }
            | CouchCommand::HostOnline { .. }
            | CouchCommand::HostPublicRoom { .. }
            | CouchCommand::SetHostCheats(_)
            | CouchCommand::ConfirmRoomPolicy(_)
            | CouchCommand::JoinRoom { .. }
            | CouchCommand::RefreshOpenRooms
            | CouchCommand::LocateRomForRoom { .. }
            | CouchCommand::SetReady(_)
            | CouchCommand::LeaveRoom
            | CouchCommand::SetPlayerName(_)
            | CouchCommand::SetRelayUrl(_)
            | CouchCommand::StartMatch
            | CouchCommand::EndMatch
            | CouchCommand::RequestSeat { .. }
            | CouchCommand::AssignSeat { .. }
            | CouchCommand::SendChat(_)
            | CouchCommand::ChooseModProfile { .. }
            | CouchCommand::ApproveAndLaunchModProfile
            | CouchCommand::LaunchUnmodifiedFromModPreview
            | CouchCommand::DismissModProfilePreview
            | CouchCommand::CompleteFtue
            | CouchCommand::SkipFtue
            | CouchCommand::OpenJoinModal
            | CouchCommand::CloseJoinModal
            | CouchCommand::OpenFreeGames
            | CouchCommand::CloseFreeGames
            | CouchCommand::RefreshFreeGames
            | CouchCommand::InstallFreeGame { .. }
            | CouchCommand::CancelFreeGame
            | CouchCommand::ConfirmCustomRelay(_)
            | CouchCommand::SetGameTitle { .. }
            | CouchCommand::SetGameGenre { .. } => return,
        }
        self.request_redraw_if_visible();
    }

    /// Save the game viewport with the physical size and filter used in this window,
    /// encoding the lossless PNG off-thread without stalling frame pacing.
    fn save_screenshot(&mut self) {
        use crate::screenshot::CaptureError;
        let dir = self.screenshot_dir.clone();
        let result = (|| {
            if self.staged_seq.is_none() {
                return Err(CaptureError::NoFrameYet);
            }
            let size = self
                .window
                .as_ref()
                .ok_or(CaptureError::NoViewport)?
                .inner_size();
            let presenter = self.presenter.as_mut().ok_or(CaptureError::NoViewport)?;
            presenter.flush_staged_copy();
            let host = presenter.staged_host_bytes();
            let renderer = self
                .frame_presenter
                .get_or_insert_with(|| crate::zoom_fill::FramePresenter::new(presenter));
            let surface = (size.width, size.height);
            let shown = presenter
                .game_area(surface, self.video.frame_shape())
                .map_or(surface, |area| (area.width, area.height));
            renderer.screenshot(presenter, shown, &self.video, host)
        })();
        match result {
            Ok(shot) => {
                let file_name = self.auto_save_screenshot.enqueue_capture(
                    dir,
                    shot.width as usize,
                    shot.height as usize,
                    shot.rgba,
                    true,
                );
                println!(
                    "[fn64-shell] screenshot queued: {file_name} ({}x{}, game viewport, {}x geometry, {:?} camera)",
                    shot.width, shot.height, self.staged_render_scale, self.video.field_camera
                );
                while let Some(toast) = self.auto_save_screenshot.poll_toast() {
                    self.save_states.post(toast.text, toast.failed);
                }
                self.request_redraw_if_visible();
            }
            Err(e) => {
                eprintln!(
                    "[fn64-shell] screenshot FAILED: {e} (target directory {}; override it \
                     with --screenshot-dir <dir>)",
                    dir.display()
                );
                self.save_states
                    .post(format!("Screenshot failed: {e}"), true);
                self.request_redraw_if_visible();
            }
        }
    }

    fn handle_resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let height = (FB_HEIGHT * 2) as f64;
        let width = match crate::widescreen::requested_aspect() {
            crate::video_config::CameraAspect::Original => (FB_WIDTH * 2) as f64,
            aspect => {
                let (n, d) = aspect.ratio();
                height * f64::from(n) / f64::from(d)
            }
        };
        let docked = cfg!(all(fn64_runtime_rom, not(fn64_game_linked))) && !self.census_armed;
        // 16:9, so a 4:3 frame and the open drawer fill the window exactly.
        let (width, height) = if docked {
            (1280.0, 720.0)
        } else {
            (width, height)
        };
        let attrs = Window::default_attributes()
            .with_fullscreen(
                self.fullscreen
                    .then_some(winit::window::Fullscreen::Borderless(None)),
            )
            .with_title(self.title.clone())
            .with_window_icon(Some(crate::app_identity::window_icon_from_rgba(
                &self.icon_rgba,
            )))
            .with_inner_size(LogicalSize::new(width, height))
            .with_min_inner_size(LogicalSize::new(FB_WIDTH as f64, FB_HEIGHT as f64));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                eprintln!("[fn64-shell] failed to create window: {e}");
                self.shutdown(event_loop, "window-create-failed", None);
                return;
            }
        };
        crate::app_identity::install_platform_icon_from_rgba(&self.icon_rgba);
        self.window_focused = window.has_focus();
        if let Some(controls) = self.audio_controls.as_ref() {
            self.audio.apply_to(controls, self.window_focused);
        }
        self.surface_occluded = initially_occluded(&window);
        let win_size = window.inner_size();
        self.window_minimized =
            window.is_minimized() == Some(true) || win_size.width == 0 || win_size.height == 0;
        self.cover_warnings(self.surface_occluded || self.window_minimized);
        match Presenter::new(Arc::clone(&window), FB_WIDTH as u32, FB_HEIGHT as u32) {
            Ok(mut px) => {
                diagnostics_export::record(DiagnosticEvent::AdapterSelected);
                px.set_occluded(self.surface_occluded);
                if let (Some(control), Some((device, queue, info, downlevel, device_token))) =
                    (self.video.geometry_control.as_ref(), px.geometry_device())
                {
                    if !control.attach_shared_device_with_downlevel_and_token(
                        device,
                        queue,
                        info,
                        downlevel,
                        device_token,
                    ) {
                        println!(
                            "[fn64-shell] presentation geometry opened its own device first; \
                             enhanced fields will be read back"
                        );
                    }
                }
                self.overlay.prepare(&px);
                // Compile and submit the ordinary presentation path before
                // the emulated/host wall epoch can be established: a
                // content-neutral black submission makes host setup precede
                // guest time (the first real field once paid 113 ms of debt).
                framebuffer::fill_opaque_black(px.frame_mut());
                let mut frame_presenter = crate::zoom_fill::FramePresenter::new(&px);
                let prewarm_size = (win_size.width.max(1), win_size.height.max(1));
                frame_presenter.prewarm(&mut px, prewarm_size, &self.video);
                let warm = if self.surface_occluded {
                    Ok(crate::present::PresentOutcome::Skipped)
                } else {
                    frame_presenter.render(&mut px, prewarm_size, &self.video)
                };
                match warm {
                    Ok(
                        crate::present::PresentOutcome::Presented
                        | crate::present::PresentOutcome::PresentedBeforeReconfigure,
                    ) => println!(
                        "[fn64-shell] window opened and presentation path prewarmed ({}x{})",
                        win_size.width, win_size.height
                    ),
                    Ok(crate::present::PresentOutcome::Skipped) => println!(
                        "[fn64-shell] window opened; no surface image available for prewarm ({}x{})",
                        win_size.width, win_size.height
                    ),
                    Err(error) => {
                        self.fail_presentation(event_loop, "presentation-prewarm-failed", error);
                        return;
                    }
                }
                if docked {
                    let mut dock = CouchDock::new(self.room.take());
                    if self.manage_saves {
                        dock.open_saves_tab();
                    }
                    px.set_dock(dock);
                }
                px.set_latency_policy(
                    self.audio.effective_latency_preset(),
                    self.video.effective_present_mode(),
                );
                self.presenter = Some(px);
                self.frame_presenter = Some(frame_presenter);
                if self.overlay.before_game && !self.surface_occluded {
                    window.request_redraw();
                }
                self.window = Some(window);
                if let Some(w) = &self.window {
                    self.window_focused = w.has_focus();
                    let sz = w.inner_size();
                    self.window_minimized =
                        w.is_minimized() == Some(true) || sz.width == 0 || sz.height == 0;
                    if let Some(controls) = self.audio_controls.as_ref() {
                        self.audio.apply_to(controls, self.window_focused);
                    }
                }
                self.commit_auto_scale_now();
                if let Some(px) = self.presenter.as_ref() {
                    let info = px.adapter_info();
                    crate::runtime_log::info(
                        "video",
                        format!(
                            "game_window_open adapter={:?} device_type={:?} backend={:?} render_scale={}x msaa={:?} present_mode={:?} renderer={} size={}x{}",
                            info.name,
                            info.device_type,
                            info.backend,
                            self.video.effective_scale_factor(),
                            self.video.effective_msaa(),
                            px.negotiated_present_mode(),
                            self.active_renderer,
                            win_size.width,
                            win_size.height,
                        ),
                    );
                }
                self.begin_game(event_loop);
            }
            Err(e) => {
                self.fail_presentation(event_loop, "presenter-create-failed", e);
            }
        }
    }

    fn handle_window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        if event_loop.exiting() {
            return;
        }
        if matches!(event, WindowEvent::RedrawRequested) {
            self.overlay.diagnostics.poll();
        }
        match &event {
            WindowEvent::KeyboardInput { event: key_ev, .. }
                if key_ev.state == ElementState::Pressed =>
            {
                // A clip shortcut must not cancel a guest's quick launch.
                let clip = self.video.replay_enabled()
                    && crate::overlay::resolve_shell_key(key_ev.physical_key, &key_ev.logical_key)
                        .is_some_and(|code| self.clip_shortcut(code));
                if !clip {
                    self.note_input();
                }
                self.input_device.on_keyboard_or_pointer();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            }
            | WindowEvent::MouseWheel { .. } => {
                self.note_input();
                self.input_device.on_keyboard_or_pointer();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let _ = self.input_device.on_cursor_moved(position.x, position.y);
            }
            _ => {}
        }
        if let Some(window) = self.window.as_ref() {
            self.overlay.on_window_event(
                &event,
                window.scale_factor() as f32,
                self.video.hud_visible(),
            );
            if self.overlay.before_game
                && !self.surface_occluded
                && !matches!(event, WindowEvent::RedrawRequested)
            {
                window.request_redraw();
            }
        }
        // Always honor PTT key-up ahead of UI event routing so a held key can
        // never stay latched if the Quick Drawer, overlay, or chat consumes it.
        if let WindowEvent::KeyboardInput { event: key_ev, .. } = &event {
            if let Some(code) = crate::overlay::resolve_shell_key(
                key_ev.physical_key,
                &key_ev.logical_key,
            ) {
                if key_ev.state == ElementState::Released {
                    if let Some(cmd) = self.ptt.on_key_release(&self.config, code) {
                        self.emit_ptt_command(cmd);
                    }
                } else if !key_ev.repeat && self.ptt.remap_mode == Some(false) {
                    if let Some(note) = self.ptt.on_remap_key_press(&mut self.config, code) {
                        if let Some(msg) = note {
                            self.couch_note(&msg);
                        }
                        self.invalidate_present_cache();
                        self.request_redraw_if_visible();
                        return;
                    }
                }
            }
        }
        // Interactive button remapping captures keyboard presses ahead of the
        // Quick Drawer so the drawer's key-isolation never swallows the bound key.
        if self.remap_capture.is_listening() {
            if let WindowEvent::KeyboardInput { event: key_ev, .. } = &event {
                if key_ev.state == ElementState::Pressed && !key_ev.repeat {
                    if let Some(code) = crate::overlay::resolve_shell_key(
                        key_ev.physical_key,
                        &key_ev.logical_key,
                    ) {
                        if self.remap_capture.on_key_press(&mut self.config, code) {
                            self.surface_remap_outcome();
                            self.invalidate_present_cache();
                            self.request_redraw_if_visible();
                            return;
                        }
                    }
                }
            }
        }
        // The drawer sees input first: Tab toggles it, and keys typed into
        // its chat must not drive the game or close the app.
        if let (Some(window), Some(dock)) = (
            &self.window,
            self.presenter.as_mut().and_then(Presenter::dock_mut),
        ) {
            if let Some(folder) = self.textures.as_mut() {
                match &event {
                    WindowEvent::HoveredFile(path)
                        if dock.showing_visuals()
                            && !textures::is_rom_file(path)
                            && !textures::is_zipped_rom_file(path) =>
                    {
                        folder.set_drop_hovered(true);
                        window.request_redraw();
                    }
                    WindowEvent::HoveredFileCancelled => {
                        folder.set_drop_hovered(false);
                    }
                    WindowEvent::DroppedFile(path)
                        if !textures::is_rom_file(path)
                            && !textures::is_zipped_rom_file(path)
                            && (dock.showing_visuals()
                                || path.is_dir()
                                || textures::is_nrm_file(path)
                                || textures::is_pack_archive_file(path)) =>
                    {
                        dock.open_visuals_tab();
                        let wake_window = Arc::downgrade(window);
                        folder.drop_path(
                            path.clone(),
                            self.video.geometry_control.clone(),
                            move || {
                                if let Some(window) = wake_window.upgrade() {
                                    window.request_redraw();
                                }
                            },
                        );
                        window.request_redraw();
                        return;
                    }
                    WindowEvent::DroppedFile(_) => {
                        folder.set_drop_hovered(false);
                    }
                    _ => {}
                }
            }
            dock.set_quick_chat_key(self.config.effective_quick_chat_key());
            let consumed = dock.on_window_event(&event, window.scale_factor() as f32);
            let quick_now = dock.quick_visible();
            let docked_now = dock.docked_visible();
            let quick_chat_now = dock.quick_chat_open();
            match &event {
                WindowEvent::KeyboardInput { event: key_ev, .. } => {
                    use winit::keyboard::{Key, NamedKey};
                    let is_tab = key_ev.logical_key == Key::Named(NamedKey::Tab);
                    let ends_chat = matches!(
                        key_ev.logical_key,
                        Key::Named(NamedKey::Escape | NamedKey::Enter)
                    );
                    if consumed && key_ev.state == ElementState::Pressed && !is_tab {
                        self.pad.clear();
                        if quick_chat_now {
                            if let Some(cmd) = self.ptt.clear_held() {
                                let _ = dock.send_to_room(&cmd);
                            }
                        } else if !quick_now && docked_now {
                            self.dock_chat_keyboard_active = !ends_chat;
                            if self.dock_chat_keyboard_active {
                                if let Some(cmd) = self.ptt.clear_held() {
                                    let _ = dock.send_to_room(&cmd);
                                }
                            }
                        }
                    } else if !consumed || is_tab || !docked_now {
                        self.dock_chat_keyboard_active = false;
                    }
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    ..
                } if !consumed => {
                    self.dock_chat_keyboard_active = false;
                }
                _ if !docked_now => {
                    self.dock_chat_keyboard_active = false;
                }
                _ => {}
            }
            if (dock.visible() || quick_chat_now || consumed)
                && matches!(
                    event,
                    WindowEvent::CursorMoved { .. }
                        | WindowEvent::MouseInput { .. }
                        | WindowEvent::MouseWheel { .. }
                        | WindowEvent::KeyboardInput { .. }
                        | WindowEvent::HoveredFile(_)
                        | WindowEvent::HoveredFileCancelled
                        | WindowEvent::DroppedFile(_)
                )
            {
                window.request_redraw();
            }
            if quick_chat_now {
                self.reconcile_mouse_capture();
            }
            // With a drawer, drops arrive as its `RomDropped` command.
            if consumed || matches!(event, WindowEvent::DroppedFile(_)) {
                self.reconcile_quick_drawer_transition();
                return;
            }
            self.reconcile_quick_drawer_transition();
        }
        match event {
            WindowEvent::CloseRequested => {
                // While the census is armed the run ends at its pump budget
                // and nowhere else.
                if self.census_armed && !self.overlay.before_game {
                    println!(
                        "[fn64-shell] close request IGNORED: FN64_PUMP_CENSUS is armed and \
                         this run ends at its pump budget"
                    );
                    return;
                }
                println!("[fn64-shell] window close requested -- exiting");
                self.close("window-close");
            }
            WindowEvent::Resized(new_size) => {
                self.invalidate_present_cache();
                if let Some(px) = self.presenter.as_mut() {
                    px.resize_surface(new_size.width.max(1), new_size.height.max(1));
                }
                // How Windows reports a minimized window.
                let gone = new_size.width == 0 || new_size.height == 0;
                self.window_minimized = gone
                    || self
                        .window
                        .as_ref()
                        .is_some_and(|w| w.is_minimized() == Some(true));
                self.cover_warnings(gone || self.window_minimized || self.surface_occluded);
                self.sync();
                if !gone {
                    self.note_auto_scale_viewport(Instant::now());
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.invalidate_present_cache();
                self.note_auto_scale_viewport(Instant::now());
            }
            #[cfg(not(fn64_game_linked))]
            WindowEvent::DroppedFile(path) => self.switch_rom(path),
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                if !focused {
                    self.dock_chat_keyboard_active = false;
                    self.ptt.cancel_remap();
                    self.clear_live_ptt();
                }
                if self.mouse_capture.on_focus_changed(focused) {
                    self.release_mouse_capture();
                }
                if !focused {
                    self.set_fast_forward_held(false);
                }
                if let Some(reason) = reconcile_pad_for_window_event(&mut self.pad, &self.config, &event) {
                    let (b, sx, sy) = self.pad.resolve();
                    println!(
                        "[fn64-shell] input: {reason} -> pad buttons={b:#06x} stick=({sx},{sy})"
                    );
                }
                if let Some(controls) = self.audio_controls.as_ref() {
                    self.audio.apply_to(controls, focused);
                }
                // Propagate focus transitions immediately so even a brief
                // background switch latches into the visibility scorecard.
                self.sync();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                let drawer_visible = self.drawer_visible();
                let target = self.config.effective_mouse_routing().target;
                let live_allowed = self.live_mouse_input_allowed();
                if self.mouse_capture.try_engage(
                    target,
                    self.window_focused,
                    self.overlay.open,
                    drawer_visible,
                    live_allowed,
                ) && !self.apply_cursor_capture_to_window(true)
                {
                    let _ = self
                        .mouse_capture
                        .on_routing_target_changed(crate::input_map::MouseRoutingTarget::Off);
                    self.release_mouse_capture();
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                if let Some(reason) = reconcile_pad_for_window_event(&mut self.pad, &self.config, &event) {
                    let (b, sx, sy) = self.pad.resolve();
                    println!(
                        "[fn64-shell] input: {reason} ({:?}) -> pad buttons={b:#06x} stick=({sx},{sy})",
                        modifiers.state()
                    );
                }
            }
            WindowEvent::Occluded(occluded) => {
                self.note_occlusion(occluded);
                self.sync();
                if !occluded {
                    self.start_game_surface(event_loop);
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.repeat {
                    return;
                }
                if let Some(code) =
                    crate::overlay::resolve_shell_key(event.physical_key, &event.logical_key)
                {
                    self.handle_key(code, event.state == ElementState::Pressed);
                }
            }
            WindowEvent::RedrawRequested if self.surface_occluded => {}
            WindowEvent::RedrawRequested if self.overlay.before_game && self.overlay.open => {
                if let (Some(window), Some(presenter), Some(frame)) =
                    (&self.window, &mut self.presenter, &mut self.frame_presenter)
                {
                    let debug = self.debug_ui_enabled.then(|| {
                        self.debug_telemetry
                            .as_ref()
                            .map(|t| t.as_ui_snapshot(self.active_renderer))
                            .unwrap_or_else(|| fn64_ui::DebugSnapshot {
                                active_renderer: self.active_renderer,
                                ..fn64_ui::DebugSnapshot::default()
                            })
                    });
                    self.overlay
                        .set_controls_context(crate::overlay::OverlayControlsContext {
                            game_title: (!self.title.is_empty()).then_some(self.title.as_str()),
                            saved_p1_accessory: to_ui_p1_accessory(self.saved_p1_accessory),
                            active_p1_accessory: to_ui_p1_accessory(self.active_p1_accessory),
                            pak_locked_reason: self
                                .mod_profile_pinned
                                .then_some("Frozen by active mod profile until relaunch."),
                        });
                    if let Err(error) = self.overlay.render_over(
                        presenter,
                        window,
                        &mut self.config,
                        &mut self.video,
                        &mut self.audio,
                        self.audio_controls.as_ref(),
                        self.window_focused,
                        &mut self.gamepads,
                        None,
                        None,
                        self.title_settings.as_mut(),
                        debug,
                        frame,
                    ) {
                        self.fail_presentation(event_loop, "settings-presentation-failed", error);
                    } else {
                        for cmd in self.overlay.take_debug_commands() {
                            self.send(EmuCommand::Debug(cmd));
                        }
                        if self.overlay.take_diagnostic_requested() {
                            self.export_diagnostics();
                        }
                        if let Some(choice) = self.overlay.take_pending_pak_choice() {
                            self.apply_couch_command(CouchCommand::SetP1Accessory(choice));
                        }
                        if self.overlay.take_pending_pak_restart() {
                            self.restart("restart-accessory", None);
                        }
                        if self.overlay.take_restart_requested() {
                            self.restart("user-restart-now", None);
                        }
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                // OS expose/redraw requests bypass the pump-side cache gate.
                self.invalidate_present_cache();
                self.present(event_loop);
            }
            _ => {}
        }
    }

    fn clip_shortcut(&self, code: KeyCode) -> bool {
        self.video.replay_enabled()
            && !self.remap_capture.is_listening()
            && crate::overlay::replay_shortcut_available(&self.config, self.overlay.open, code)
    }

    fn handle_key(&mut self, code: KeyCode, pressed: bool) {
        if !pressed {
            if let Some(cmd) = self.ptt.on_key_release(&self.config, code) {
                self.emit_ptt_command(cmd);
            }
        }
        #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
        if self.recording.strong_count() != 0 && super::recording::blocked_key(code) {
            return;
        }
        // While the settings panel is OPEN, F1/F2/F3 select its tabs.
        if self.overlay.open && pressed {
            let tab = match code {
                KeyCode::F1 => Some(crate::overlay::Tab::Input),
                KeyCode::F2 => Some(crate::overlay::Tab::Video),
                KeyCode::F3 => Some(crate::overlay::Tab::Audio),
                _ => None,
            };
            if let Some(tab) = tab {
                self.overlay.select_tab(tab);
                return;
            }
        }
        // Shell chords, never game input, checked ahead of `pad.apply`.
        if pressed && self.ptt.remap_mode == Some(false) {
            if let Some(note) = self.ptt.on_remap_key_press(&mut self.config, code) {
                if let Some(msg) = note {
                    self.couch_note(&msg);
                }
                self.invalidate_present_cache();
                self.request_redraw_if_visible();
                return;
            }
        }
        if pressed
            && self.remap_capture.is_listening()
            && self.remap_capture.on_key_press(&mut self.config, code)
        {
            self.surface_remap_outcome();
            self.invalidate_present_cache();
            self.request_redraw_if_visible();
            return;
        }
        if code == KeyCode::F2 && pressed {
            self.save_screenshot();
            return;
        }
        if pressed
            && !self.overlay.open
            && AutoSaveScreenshotHook::on_screenshot_hotkey(
                &mut self.auto_save_screenshot,
                &self.config,
                code,
            ) == AutoSaveScreenshotAction::CaptureScreenshot
        {
            self.save_screenshot();
            return;
        }
        if code == KeyCode::F3 && pressed {
            self.video.set_hud(!self.video.hud_visible());
            self.video.save();
            self.invalidate_present_cache();
            self.request_redraw_if_visible();
            println!(
                "[fn64-shell] stack/fps HUD {} (F3)",
                if self.video.hud_visible() { "on" } else { "off" }
            );
            return;
        }
        if self.clip_shortcut(code) {
            if pressed {
                self.apply_couch_command(CouchCommand::SaveInstantReplay);
            }
            return;
        }
        if code == KeyCode::F4
            && !self.overlay.open
            && self.video.hud_visible()
            && self.video.geometry_control.is_some()
            && crate::overlay::shortcut_unbound(&self.config, code)
        {
            if let Some(id) = self.video.resolution_key().map(str::to_owned) {
                if pressed {
                    use crate::video_config::RenderResolution::{Auto, Double, Native, Quadruple};
                    let next = match self.video.game_resolution() {
                        Native => Double,
                        Double => Quadruple,
                        Quadruple => Auto,
                        Auto => Native,
                    };
                    self.video.set_game_resolution(&id, next);
                    if next == Auto {
                        self.commit_auto_scale_now();
                    }
                    self.video.save();
                    self.invalidate_present_cache();
                    self.request_redraw_if_visible();
                }
                return;
            }
        }
        if matches!(code, SAVE_STATE_KEY | LOAD_STATE_KEY)
            && !self.overlay.open
            && crate::overlay::shortcut_unbound(&self.config, code)
        {
            if pressed {
                let slot = self.state_slot;
                match code {
                    SAVE_STATE_KEY => self.dispatch_save_state(slot),
                    _ => self.dispatch_load_state(slot),
                }
            }
            return;
        }
        if code == KeyCode::F7
            && !self.overlay.open
            && crate::overlay::shortcut_unbound(&self.config, code)
        {
            if pressed {
                self.apply_couch_command(CouchCommand::ToggleSoloScreenCrop);
                self.request_redraw_if_visible();
            }
            return;
        }
        if code == KeyCode::F6
            && !self.overlay.open
            && crate::overlay::shortcut_unbound(&self.config, code)
        {
            if pressed {
                let next = self.video.effective_frame_rate().cycle_next();
                self.video.set_frame_rate(next);
                self.video.save();
                self.display_pacer.set_target(next.presentation());
                self.save_states
                    .post(format!("Frame rate target: {}", next.label()), false);
                self.invalidate_present_cache();
                self.request_redraw_if_visible();
            }
            return;
        }
        if code == KeyCode::F1 && pressed {
            if let Some(dock) = self.presenter.as_mut().and_then(Presenter::dock_mut) {
                let _ = dock.toggle_quick_drawer();
                self.reconcile_quick_drawer_transition();
                self.request_redraw_if_visible();
            } else {
                let was_open = self.overlay.open;
                self.overlay.toggle();
                self.invalidate_present_cache();
                self.request_redraw_if_visible();
                if self.overlay.open {
                    self.pad.clear();
                    self.set_fast_forward_held(false);
                    self.ptt.cancel_remap();
                    self.clear_live_ptt();
                    if self.mouse_capture.on_overlay_visibility_changed(true) {
                        self.release_mouse_capture();
                    }
                } else if was_open {
                    self.gamepads.suppress_p1_until_nav_release();
                }
            }
            return;
        }
        if code == KeyCode::F11 && pressed {
            if let Some(window) = self.window.as_ref() {
                let next = match window.fullscreen() {
                    Some(_) => None,
                    None => Some(winit::window::Fullscreen::Borderless(None)),
                };
                window.set_fullscreen(next);
            }
            self.invalidate_present_cache();
            self.request_redraw_if_visible();
            return;
        }
        if self.overlay.open {
            if !pressed {
                return;
            }
            if code == KeyCode::Escape {
                if self.overlay.capture.is_some() {
                    self.overlay.capture = None;
                } else {
                    self.overlay.toggle();
                    self.invalidate_present_cache();
                }
                return;
            }
            self.overlay.apply_key_capture(&mut self.config, code);
            return;
        }
        if code == KeyCode::Escape && pressed {
            if self.mouse_capture.on_escape_pressed() {
                self.release_mouse_capture();
                self.request_redraw_if_visible();
                return;
            }
            if self.census_armed {
                println!(
                    "[fn64-shell] Esc IGNORED: FN64_PUMP_CENSUS is armed and \
                     this run ends at its pump budget"
                );
                return;
            }
            // Esc exits fullscreen first; otherwise toggles the Quick Drawer
            // and NEVER silently quits a game or drops an online match seat.
            if let Some(window) = self.window.as_ref().filter(|w| w.fullscreen().is_some()) {
                window.set_fullscreen(None);
                self.invalidate_present_cache();
                self.request_redraw_if_visible();
                return;
            }
            if let Some(dock) = self.presenter.as_mut().and_then(Presenter::dock_mut) {
                let _ = dock.toggle_quick_drawer();
                self.reconcile_quick_drawer_transition();
                self.request_redraw_if_visible();
            } else {
                let was_open = self.overlay.open;
                self.overlay.toggle();
                self.invalidate_present_cache();
                self.request_redraw_if_visible();
                if self.overlay.open {
                    self.pad.clear();
                    self.set_fast_forward_held(false);
                    self.ptt.cancel_remap();
                    self.clear_live_ptt();
                    if self.mouse_capture.on_overlay_visibility_changed(true) {
                        self.release_mouse_capture();
                    }
                } else if was_open {
                    self.gamepads.suppress_p1_until_nav_release();
                }
            }
            return;
        }
        let (handled_ptt, ptt_cmd) = self.ptt.on_key_event(
            &self.config,
            code,
            pressed,
            self.overlay.open || self.ui_owns_input(),
        );
        if let Some(cmd) = ptt_cmd {
            self.emit_ptt_command(cmd);
        }
        if handled_ptt {
            return;
        }
        if !self.overlay.open && self.config.effective_fast_forward_key() == Some(code) {
            if pressed {
                if let Some(reason) = self.effective_fast_forward_block_reason() {
                    self.set_fast_forward_held(false);
                    if !self.fast_forward_block_notified {
                        self.fast_forward_block_notified = true;
                        self.save_states.post(reason.to_owned(), true);
                        self.couch_note(reason);
                        self.request_redraw_if_visible();
                    }
                } else {
                    self.fast_forward_block_notified = false;
                    self.set_fast_forward_held(true);
                }
            } else {
                self.fast_forward_block_notified = false;
                self.set_fast_forward_held(false);
            }
            return;
        }
        if self.ui_owns_input() {
            return;
        }
        if self.pad.apply(&self.config, code, pressed) {
            let (b, sx, sy) = self.pad.resolve();
            println!(
                "[fn64-shell] input: key {code:?} {} -> pad buttons={b:#06x} stick=({sx},{sy})",
                if pressed { "down" } else { "up" }
            );
        }
    }

    fn handle_about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if event_loop.exiting() {
            return;
        }
        #[cfg(target_os = "macos")]
        if self
            .thermal_sample
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            crate::perf::refresh_thermal();
            self.thermal_sample = Some(Instant::now());
        }
        #[cfg(not(fn64_game_linked))]
        self.poll_switch();
        #[cfg(not(fn64_game_linked))]
        if let Some(building) = self.native.as_ref().and_then(NativeBuild::take_building) {
            crate::perf::set_build_running(building);
        }
        // Chat and notices must show even while the game waits for a player.
        let dock = self.presenter.as_mut().and_then(Presenter::dock_mut);
        if let Some(crop) = dock.and_then(|dock| dock.take_room_change().then(|| dock.auto_crop()))
        {
            self.video.auto_crop = crop;
            self.request_redraw_if_visible();
        }
        // When the Quick Drawer is open and the legacy Settings overlay is
        // closed, poll gamepads directly so `sync_overlay` does not clear an
        // in-progress studio stick calibration sweep.
        if self.quick_drawer_visible() && !self.overlay.open {
            self.gamepads.poll();
            if matches!(
                self.gamepads.sticks.status(),
                fn64_ui::StickCalibration::Measuring { ready: true }
            ) {
                self.gamepads
                    .sticks
                    .command(&fn64_ui::UiCommand::SaveStick, &mut self.config);
                self.couch_note("Stick calibration saved.");
                self.invalidate_present_cache();
                self.request_redraw_if_visible();
            }
        } else {
            self.overlay.poll_gamepads(&mut self.gamepads);
        }
        let p1_family = crate::gamepad::database::detect_p1_family(&self.gamepads);
        self.input_device.sync_p1_family(p1_family);
        let pad_capture_active = self.overlay.controls_awaiting_raw_pad_input();
        let pad_press = self.gamepads.take_pressed();
        let (raw_sx, raw_sy) = self.gamepads.raw_stick();
        if pad_press.is_some()
            || raw_sx.abs() > GLYPH_STICK_ACTIVITY_THRESHOLD
            || raw_sy.abs() > GLYPH_STICK_ACTIVITY_THRESHOLD
        {
            self.note_input();
            self.input_device.on_gamepad_activity(p1_family);
        }
        let poll_now = Instant::now();
        if self.remap_capture.poll(poll_now) {
            self.surface_remap_outcome();
            self.invalidate_present_cache();
            self.request_redraw_if_visible();
        } else {
            let secs = self
                .remap_capture
                .listening_state(poll_now)
                .map(|s| s.remaining_secs);
            if secs != self.last_remap_secs {
                self.last_remap_secs = secs;
                self.request_redraw_if_visible();
            }
        }
        while let Some(toast) = self.auto_save_screenshot.poll_toast() {
            self.save_states.post(toast.text, toast.failed);
            self.request_redraw_if_visible();
        }
        if pad_capture_active {
            if let Some(button) = pad_press {
                self.overlay.apply_pad_capture(&mut self.config, button);
            }
            let _ = self.gamepads.poll_ui_nav(Instant::now(), false);
        } else if self.ptt.remap_mode == Some(true) {
            if let Some(button) = pad_press {
                if button != gilrs::Button::Unknown {
                    self.config.ptt_gamepad_button = Some(button);
                    self.config.save();
                    self.ptt.cancel_remap();
                    let label = self.config.ptt_gamepad_label();
                    self.couch_note(&format!("Bound Push-to-Talk button to {label}."));
                    self.invalidate_present_cache();
                    self.request_redraw_if_visible();
                }
            }
            let _ = self.gamepads.poll_ui_nav(Instant::now(), false);
        } else if self.remap_capture.is_listening() {
            if let Some(button) = pad_press {
                if self.remap_capture.on_pad_press(&mut self.config, button) {
                    self.surface_remap_outcome();
                    self.invalidate_present_cache();
                    self.request_redraw_if_visible();
                }
            }
            let _ = self.gamepads.poll_ui_nav(Instant::now(), false);
        } else {
            let was_overlay_open = self.overlay.open;
            let was_quick_open = self.quick_drawer_visible();
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            let recording_active = self.recording.strong_count() != 0;
            #[cfg(any(not(feature = "play-recording"), fn64_game_linked))]
            let recording_active = false;
            let held = self.gamepads.is_pressed(gilrs::Button::South);
            let mut nav_changed = self
                .presenter
                .as_mut()
                .and_then(Presenter::dock_mut)
                .is_some_and(|dock| dock.sync_gamepad_ptt(held, self.window_focused));
            let mut nav_events = self
                .gamepads
                .poll_ui_nav(Instant::now(), was_overlay_open || was_quick_open);
            // Guide / Home button toggles the Quick Drawer consistently alongside F1.
            if should_toggle_quick_drawer_for_pad_press(pad_press, recording_active)
                && !nav_events.contains(&fn64_ui::GamepadNavEvent::ToggleOverlay)
            {
                nav_events.push(fn64_ui::GamepadNavEvent::ToggleOverlay);
            }
            for ev in nav_events {
                self.input_device.on_gamepad_activity(p1_family);
                if recording_active && matches!(ev, fn64_ui::GamepadNavEvent::ToggleOverlay) {
                    continue;
                }
                if self.overlay.open {
                    if self.overlay.handle_gamepad_nav(ev) {
                        nav_changed = true;
                    }
                } else if matches!(ev, fn64_ui::GamepadNavEvent::ToggleOverlay) {
                    if let Some(dock) = self.presenter.as_mut().and_then(Presenter::dock_mut) {
                        dock.toggle_quick_drawer();
                        nav_changed = true;
                    } else if self.overlay.handle_gamepad_nav(ev) {
                        nav_changed = true;
                    }
                } else if let Some(dock) = self
                    .presenter
                    .as_mut()
                    .and_then(Presenter::dock_mut)
                    .filter(|dock| dock.quick_visible())
                {
                    if dock.handle_gamepad_nav(ev) {
                        nav_changed = true;
                    }
                }
            }
            if nav_changed {
                let now_overlay_open = self.overlay.open;
                let now_quick_open = self.quick_drawer_visible();
                let opened_modal =
                    (!was_overlay_open && now_overlay_open) || (!was_quick_open && now_quick_open);
                let closed_modal =
                    (was_overlay_open && !now_overlay_open) || (was_quick_open && !now_quick_open);
                if opened_modal {
                    self.pad.clear();
                    self.set_fast_forward_held(false);
                    if self.mouse_capture.on_drawer_visibility_changed(true) {
                        self.release_mouse_capture();
                    }
                } else if closed_modal {
                    self.gamepads.suppress_p1_until_nav_release();
                }
                self.reconcile_quick_drawer_transition();
                if was_overlay_open != now_overlay_open || was_quick_open != now_quick_open {
                    self.invalidate_present_cache();
                }
                if !self.surface_occluded {
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
        }
        if self.overlay.before_game {
            if self.overlay.open {
                if pad_press.is_some()
                    || self
                        .overlay
                        .stick_changed(self.gamepads.raw_stick(), self.gamepads.sticks.status())
                {
                    self.request_redraw_if_visible();
                }
                event_loop.set_control_flow(ControlFlow::WaitUntil(
                    Instant::now() + Duration::from_millis(32),
                ));
                return;
            }
            self.overlay.before_game = false;
            self.begin_game(event_loop);
            if event_loop.exiting() {
                return;
            }
        }
        self.ptt.pad_held = self.window_focused
            && !self.overlay.open
            && !self.ui_owns_input()
            && !self.remap_capture.is_listening()
            && self.ptt.remap_mode.is_none()
            && self
                .config
                .ptt_gamepad_button
                .is_some_and(|btn| self.gamepads.is_pressed(btn));
        self.sync_live_ptt();
        if self.owes_a_warning {
            // A presentation can be skipped, and a waiting game asks for none.
            self.request_redraw_if_visible();
        }
        let now = Instant::now();
        if let Some(window) = &self.window {
            let focused = window.has_focus();
            let sz = window.inner_size();
            let minimized = window.is_minimized() == Some(true) || sz.width == 0 || sz.height == 0;
            if focused != self.window_focused || minimized != self.window_minimized {
                self.window_focused = focused;
                self.window_minimized = minimized;
                if let Some(controls) = self.audio_controls.as_ref() {
                    self.audio.apply_to(controls, focused);
                }
                self.sync();
            }
        }
        let auto_save_blocked = self.netplay_active || self.recording_active();
        match AutoSaveScreenshotHook::on_periodic_tick(
            &mut self.auto_save_screenshot,
            now,
            auto_save_blocked,
        ) {
            AutoSaveScreenshotAction::TriggerAutoSave => {
                self.dispatch_save_auto();
            }
            AutoSaveScreenshotAction::CaptureScreenshot => {
                self.save_screenshot();
            }
            AutoSaveScreenshotAction::None => {}
        }
        let mut next_wake = now + GAMEPAD_POLL;
        if self.video.is_auto_resolution() {
            if let Some(decision) = self.auto_scale.poll(now) {
                self.video.set_auto_resolved_scale(decision.scale);
                self.invalidate_present_cache();
                self.request_redraw_if_visible();
            }
            if let Some(deadline) = self.auto_scale.next_deadline() {
                next_wake = next_wake.min(deadline);
            }
        }
        // Drive pending-free 120 Hz guarded 3D motion deadlines independently
        // of `self.pending`: wakes between guest deliveries ONLY when motion is
        // locked on a verified pair and unsuspended, never synthesizing guest
        // payloads or touching audio/input/saves.
        let motion_ctx = self.motion_context();
        self.motion
            .sync_context(motion_ctx, self.video.geometry_control.as_ref());
        if self.pending.is_none() {
            if let Some(control) = self.video.geometry_control.clone() {
                match self.motion.poll_deadline(now, &control, &self.video) {
                    motion::MotionDeadlineAction::PresentResident { image, alpha, .. } => {
                        self.present_motion_subframe(event_loop, &image, alpha);
                    }
                    motion::MotionDeadlineAction::SnapToOrdinary => {
                        self.request_redraw_if_visible();
                    }
                    motion::MotionDeadlineAction::HoldOneSlot
                    | motion::MotionDeadlineAction::None => {}
                }
            }
            if let Some(deadline) = self.motion.next_deadline() {
                next_wake = next_wake.min(deadline);
            }
        }
        // Drive timer-based host display ticks when a throttled fresh guest
        // frame is waiting in `self.pending` and the settings overlay is closed.
        if !self.surface_occluded && !self.needs_every_presentation && !self.overlay.open {
            let has_pending_display_work = self.pending.is_some();
            match self
                .display_pacer
                .poll_display_tick(now, has_pending_display_work)
            {
                crate::timing::HostPresentDecision::PresentNow => {
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                    if let Some(deadline) = self.display_pacer.next_deadline() {
                        next_wake = next_wake.min(deadline);
                    }
                }
                crate::timing::HostPresentDecision::WaitUntil(deadline) => {
                    next_wake = next_wake.min(deadline);
                }
                crate::timing::HostPresentDecision::Idle => {}
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(next_wake));
    }

    fn current_game_viewport(&self) -> Option<(u32, u32)> {
        let window = self.window.as_ref()?;
        let size = window.inner_size();
        let surface = (size.width.max(1), size.height.max(1));
        let area = self
            .presenter
            .as_ref()
            .and_then(|px| px.game_area(surface, self.video.frame_shape()));
        let vp = crate::zoom_fill::docked_viewport(
            surface,
            area,
            self.staged_source_size,
            &self.video,
        );
        Some((vp.width.max(1), vp.height.max(1)))
    }

    fn note_auto_scale_viewport(&mut self, now: Instant) {
        if !self.video.is_auto_resolution() {
            return;
        }
        if let Some(vp) = self.current_game_viewport() {
            self.auto_scale
                .note_viewport_change(vp, self.staged_source_size, now);
        }
    }

    fn emit_ptt_command(&mut self, cmd: CouchCommand) {
        if let Some(dock) = self.presenter.as_mut().and_then(Presenter::dock_mut) {
            let _ = dock.send_to_room(&cmd);
        }
    }

    fn sync_live_ptt(&mut self) {
        if let Some(cmd) = self.ptt.sync_command() {
            self.emit_ptt_command(cmd);
        }
    }

    fn clear_live_ptt(&mut self) {
        if let Some(cmd) = self.ptt.clear_held() {
            self.emit_ptt_command(cmd);
        }
    }

    fn commit_auto_scale_now(&mut self) {
        if !self.video.is_auto_resolution() {
            return;
        }
        if let Some(vp) = self.current_game_viewport() {
            let decision = self.auto_scale.commit_now(vp, self.staged_source_size);
            self.video.set_auto_resolved_scale(decision.scale);
        }
    }

    fn handle_session_event(&mut self, event_loop: &ActiveEventLoop, event: SessionEvent) {
        match event {
            SessionEvent::Ready => {}
            SessionEvent::FrameReady => {
                self.take_frame();
                if self.pending.is_none() {
                    return;
                }
                if self.surface_occluded {
                    // Hidden windows can stop receiving RedrawRequested; the
                    // CPU-side diagnostics that need every field already ran
                    // on fn64-emu, but each still owes a (skipped) report.
                    if self.needs_every_presentation {
                        self.invalidate_present_cache();
                        self.present(event_loop);
                    }
                } else if self.needs_every_presentation {
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                } else {
                    match self.display_pacer.on_guest_frame_ready(Instant::now()) {
                        crate::timing::HostPresentDecision::PresentNow => {
                            if let Some(window) = &self.window {
                                window.request_redraw();
                            }
                        }
                        crate::timing::HostPresentDecision::WaitUntil(_)
                        | crate::timing::HostPresentDecision::Idle => {
                            // Hold latest guest frame in `self.pending` until
                            // the host display pacer deadline fires.
                        }
                    }
                }
            }
            SessionEvent::Stays => self.show_why_the_game_stays(),
            SessionEvent::Exited => {
                // The player left, or fn64-emu ended on its own (bounded run,
                // frame trip, failure); its teardown already ran. Join after
                // the loop returns.
                if let Some(path) = self.restart.leaving() {
                    self.exit_path = path;
                }
                self.shutdown_sent = true;
                event_loop.exit();
            }
        }
    }
}

/// Reconcile held keyboard pad state against window focus loss and live OS
/// modifier updates.
///
/// On macOS/AppKit, a focus-stealing shortcut (e.g. `Cmd+Shift+...`) or
/// `flagsChanged:` quirk can drop the `KeyboardInput` key-up for `ShiftLeft`
/// (N64 `Z`), leaving `Z` permanently latched because gamepad input is OR'd
/// with keyboard input. Clearing held state on `Focused(false)` and reconciling
/// modifier keys on `ModifiersChanged` closes both paths.
fn reconcile_pad_for_window_event(
    pad: &mut PadState,
    config: &InputConfig,
    event: &WindowEvent,
) -> Option<&'static str> {
    match event {
        WindowEvent::Focused(false) => pad.clear_if_active().then_some("focus-lost"),
        WindowEvent::ModifiersChanged(modifiers) => pad
            .sync_modifiers(config, (*modifiers).into())
            .then_some("modifiers-synced"),
        _ => None,
    }
}

fn initially_occluded(window: &Window) -> bool {
    #[cfg(target_os = "macos")]
    {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = window.window_handle() {
            if let RawWindowHandle::AppKit(appkit) = handle.as_raw() {
                // Winit's AppKit handle borrows this live NSView. resumed()
                // runs on the main thread, where NSWindow state is valid.
                let view = unsafe { appkit.ns_view.cast::<objc2_app_kit::NSView>().as_ref() };
                if let Some(window) = view.window() {
                    return !window
                        .occlusionState()
                        .contains(objc2_app_kit::NSWindowOcclusionState::Visible);
                }
            }
        }
    }
    window.is_visible() == Some(false) || window.is_minimized() == Some(true)
}

/// Honest block reason for offline auto-save/auto-load operations so neither
/// online matches nor active lab recordings are interrupted by auto-save.
fn auto_save_block_reason(netplay_active: bool, recording_active: bool) -> Option<&'static str> {
    if netplay_active {
        Some("Auto-save is disabled during online matches.")
    } else if recording_active {
        Some("Auto-save is disabled while recording.")
    } else {
        None
    }
}

fn apply_controller_studio_command_for_port(
    command: &CouchCommand,
    port: usize,
    config: &mut InputConfig,
    gamepads: &mut Gamepads,
    remap_capture: &mut InteractiveRemapCapture,
    prefer_gamepad: bool,
    now: Instant,
) -> Option<&'static str> {
    match command {
        CouchCommand::SelectControllerPreset(preset) => {
            crate::input_presets::apply_controller_preset_for_port(config, port, *preset);
            config.save();
            None
        }
        CouchCommand::BeginButtonRemap(ui_button) => {
            let mode = if prefer_gamepad || port > 0 {
                RemapInputMode::Gamepad
            } else {
                RemapInputMode::KeyboardMouse
            };
            remap_capture.begin_for_port(port, N64Button::from_ui(*ui_button), mode, now);
            None
        }
        CouchCommand::CancelButtonRemap => {
            let _ = remap_capture.cancel();
            None
        }
        CouchCommand::BeginStickCalibration => {
            if !gamepads.sticks.begin_studio_sweep() {
                Some("Connect a controller and center the stick to calibrate.")
            } else {
                None
            }
        }
        CouchCommand::ResetStickCalibration => {
            gamepads.sticks.reset_active_device(config);
            None
        }
        CouchCommand::SetStickDeadzonePercent(pct) => {
            if config.active_game_id().is_some() {
                let _ = config.enable_active_game_profile();
            }
            config.set_deadzone_percent(*pct);
            config.save();
            None
        }
        CouchCommand::SetRumbleEnabled(enabled) => {
            if config.active_game_id().is_some() {
                let _ = config.enable_active_game_profile();
            }
            config.set_rumble_enabled(*enabled);
            gamepads.apply_rumble_config(config);
            config.save();
            None
        }
        CouchCommand::SetControlScope(scope) => {
            // Non-destructive: viewing Global never deletes a saved per-game profile.
            if matches!(scope, fn64_ui::ControlScope::PerGame) {
                let _ = config.enable_active_game_profile();
                config.save();
            }
            None
        }
        CouchCommand::UseGlobalControlsForGame => {
            if config.reset_active_game_profile() {
                config.save();
            }
            Some("Using default layout for this game.")
        }
        CouchCommand::KeepControlsForGameOnly => {
            let _ = config.enable_active_game_profile();
            config.save();
            Some("Saved layout for this game.")
        }
        CouchCommand::KeepControlsForEveryGame => {
            config.promote_port_controls_to_global(port);
            config.save();
            Some("Saved layout for every game.")
        }
        CouchCommand::SwapPhysicalPadButton {
            port: target_port,
            physical,
            target,
        } => {
            let port_idx = usize::from((*target_port).clamp(1, 4) - 1);
            if let Some(gilrs_btn) = crate::gamepad::gilrs_button_from_physical(*physical) {
                if config.active_game_id().is_some() {
                    let _ = config.enable_active_game_profile();
                }
                config.swap_physical_pad_button_for_port(
                    port_idx,
                    gilrs_btn,
                    target.map(N64Button::from_ui),
                );
                config.save();
            }
            None
        }
        CouchCommand::SetControllerProfileOverride { port: target_port, profile } => {
            if config.active_game_id().is_some() {
                let _ = config.enable_active_game_profile();
            }
            config.set_profile_override(*target_port, *profile);
            config.save();
            None
        }
        CouchCommand::SelectControlPresetById(id) => {
            if config.active_game_id().is_some() {
                let _ = config.enable_active_game_profile();
            }
            if crate::input_presets::apply_preset_by_id(config, port, id) {
                config.save();
            }
            None
        }
        CouchCommand::SaveCustomControlPreset { name } => {
            let _ = config.save_custom_preset(name, port);
            config.save();
            Some("Saved custom control preset.")
        }
        CouchCommand::DuplicateControlPreset {
            source_id,
            new_name,
        } => {
            if let Some(created) = config.duplicate_preset(source_id, new_name, port) {
                let _ = crate::input_presets::apply_preset_by_id(config, port, &created.id);
                config.save();
                Some("Duplicated control preset.")
            } else {
                None
            }
        }
        CouchCommand::RenameCustomControlPreset { id, new_name } => {
            if config.rename_custom_preset(id, new_name) {
                config.save();
            }
            None
        }
        CouchCommand::DeleteCustomControlPreset { id } => {
            if config.delete_custom_preset(id) {
                config.save();
                Some("Deleted custom control preset.")
            } else {
                None
            }
        }
        CouchCommand::ResetControlsToDefault => {
            config.restore_defaults();
            config.save();
            Some("Reset controls to default.")
        }
        CouchCommand::ClearButtonBinding { button, gamepad } => {
            let btn = N64Button::from_ui(*button);
            if *gamepad {
                config.unbind_pad_for_port(port, btn);
            } else {
                config.unbind_key(crate::input_map::BindTarget::Button(btn));
            }
            config.save();
            None
        }
        CouchCommand::ClearStickKeyBinding(dir) => {
            let sdir = match dir {
                fn64_ui::StickDir::Up => crate::input_map::StickDir::Up,
                fn64_ui::StickDir::Down => crate::input_map::StickDir::Down,
                fn64_ui::StickDir::Left => crate::input_map::StickDir::Left,
                fn64_ui::StickDir::Right => crate::input_map::StickDir::Right,
            };
            config.unbind_key(crate::input_map::BindTarget::Stick(sdir));
            config.save();
            None
        }
        _ => None,
    }
}

fn sanitize_save_filename(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "battery_save".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(target_os = "macos")]
fn pick_battery_save_export_path(suggested: &str) -> Result<Option<std::path::PathBuf>, String> {
    let escaped = suggested.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "POSIX path of (choose file name with prompt \"Export N64 Battery Save\" default name \"{escaped}\")"
    );
    let output = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .output()
        .map_err(|err| format!("Cannot open save dialog: {err}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!path.is_empty()).then(|| std::path::PathBuf::from(path)))
}

#[cfg(all(not(target_os = "macos"), not(windows)))]
fn pick_battery_save_export_path(suggested: &str) -> Result<Option<std::path::PathBuf>, String> {
    if let Ok(output) = std::process::Command::new("zenity")
        .args([
            "--file-selection",
            "--save",
            "--confirm-overwrite",
            &format!("--filename={suggested}"),
            "--title=Export N64 Battery Save",
        ])
        .output()
    {
        if output.status.success() {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            return Ok((!path.is_empty()).then(|| std::path::PathBuf::from(path)));
        }
        return Ok(None);
    }
    Err("No file picker available (install zenity or use `fn64 saves export`).".to_owned())
}

#[cfg(windows)]
fn pick_battery_save_export_path(suggested: &str) -> Result<Option<std::path::PathBuf>, String> {
    let escaped = suggested.replace('\'', "''");
    let script = format!(
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
        Add-Type -AssemblyName System.Windows.Forms; \
        $d = New-Object System.Windows.Forms.SaveFileDialog; \
        $d.Title = 'Export N64 Battery Save'; \
        $d.FileName = '{escaped}'; \
        $d.Filter = 'Battery Save (*.sav)|*.sav|All Files (*.*)|*.*'; \
        if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{ Write-Output $d.FileName }}"
    );
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", &script])
        .output()
        .map_err(|err| format!("Cannot open save dialog: {err}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!path.is_empty()).then(|| std::path::PathBuf::from(path)))
}

#[cfg(test)]
fn apply_controller_studio_command(
    command: &CouchCommand,
    config: &mut InputConfig,
    gamepads: &mut Gamepads,
    remap_capture: &mut InteractiveRemapCapture,
    prefer_gamepad: bool,
    now: Instant,
) -> Option<&'static str> {
    apply_controller_studio_command_for_port(
        command,
        0,
        config,
        gamepads,
        remap_capture,
        prefer_gamepad,
        now,
    )
}

fn key_to_fast_forward_hotkey(key: crate::input_map::FastForwardKey) -> FastForwardHotkey {
    match key {
        crate::input_map::FastForwardKey::Key(KeyCode::Space) => FastForwardHotkey::Space,
        crate::input_map::FastForwardKey::Key(KeyCode::Backquote) => FastForwardHotkey::Backquote,
        crate::input_map::FastForwardKey::Key(KeyCode::F8) => FastForwardHotkey::F8,
        _ => FastForwardHotkey::Disabled,
    }
}

fn fast_forward_hotkey_to_key(hotkey: FastForwardHotkey) -> crate::input_map::FastForwardKey {
    match hotkey {
        FastForwardHotkey::Space => crate::input_map::FastForwardKey::Key(KeyCode::Space),
        FastForwardHotkey::Backquote => crate::input_map::FastForwardKey::Key(KeyCode::Backquote),
        FastForwardHotkey::F8 => crate::input_map::FastForwardKey::Key(KeyCode::F8),
        FastForwardHotkey::Disabled => crate::input_map::FastForwardKey::Disabled,
    }
}

fn to_ui_p1_accessory(
    accessory: crate::cartridge_accessories::PortOneAccessory,
) -> P1AccessoryChoice {
    match accessory {
        crate::cartridge_accessories::PortOneAccessory::RumblePak => P1AccessoryChoice::RumblePak,
        crate::cartridge_accessories::PortOneAccessory::ControllerPak => {
            P1AccessoryChoice::ControllerPak
        }
        crate::cartridge_accessories::PortOneAccessory::None => P1AccessoryChoice::None,
    }
}

fn from_ui_p1_accessory(
    choice: P1AccessoryChoice,
) -> crate::cartridge_accessories::PortOneAccessory {
    match choice {
        P1AccessoryChoice::RumblePak => crate::cartridge_accessories::PortOneAccessory::RumblePak,
        P1AccessoryChoice::ControllerPak => {
            crate::cartridge_accessories::PortOneAccessory::ControllerPak
        }
        P1AccessoryChoice::None => crate::cartridge_accessories::PortOneAccessory::None,
    }
}

impl ApplicationHandler<SessionEvent> for WindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.handle_resumed(event_loop);
        self.sync();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: SessionEvent) {
        self.handle_session_event(event_loop, event);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        self.handle_window_event(event_loop, event);
        self.sync();
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            if self.mouse_capture.is_captured()
                && self.window_focused
                && !self.input_isolation().blocks_mouse_capture()
            {
                if let Some(session) = &self.session {
                    session.mouse().push_raw_delta(dx, dy);
                    self.note_input();
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.handle_about_to_wait(event_loop);
        self.sync();
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // On macOS `applicationWillTerminate:` reaches this irreversible
        // callback while `run_app` is still on the stack. Join fn64-emu here so
        // its ABI teardown completes before process teardown can begin. Its
        // panic, if any, is kept for `finish`: unwinding from here would cross
        // AppKit frames.
        self.join_session();
        self.gamepads.sticks.finish(&mut self.config);
    }
}

fn apply_latency_preset_choice(
    audio: &mut crate::audio_config::AudioConfig,
    audio_controls: Option<&fn64_audio::AudioPresentationControls>,
    window_focused: bool,
    choice: fn64_ui::couch::LatencyPresetChoice,
) -> crate::audio_config::LatencyPreset {
    let preset = match choice {
        fn64_ui::couch::LatencyPresetChoice::Safe => crate::audio_config::LatencyPreset::Safe,
        fn64_ui::couch::LatencyPresetChoice::Low => crate::audio_config::LatencyPreset::Low,
    };
    audio.set_latency_preset(preset);
    audio.save();
    if let Some(controls) = audio_controls {
        audio.apply_to(controls, window_focused);
    }
    preset
}

fn apply_visual_preset_choice(
    presets: &mut crate::video_config::PresetHistory,
    video: &mut crate::video_config::VideoConfig,
    auto_scale: &mut crate::zoom_fill::AutoScaleController,
    viewport: Option<(u32, u32)>,
    source_size: (u32, u32),
    choice: Option<fn64_ui::couch::VisualPreset>,
) {
    presets.select(video, choice);
    if video.is_auto_resolution() {
        if let Some(vp) = viewport {
            let decision = auto_scale.commit_now(vp, source_size);
            video.set_auto_resolved_scale(decision.scale);
        }
    }
}

#[cfg(test)]
mod latency_and_auto_tests {
    #[test]
    fn crop_changes_only_the_window_presentation() {
        use fn64_ui::settings::SoloScreenCrop;
        let mut video = crate::video_config::VideoConfig::default();
        let baseline = super::video_key(&video);
        video.auto_crop = fn64_render_wgpu::SoloScreenCrop::Split2pBottom;
        video.toggle_solo_screen_crop();
        assert_eq!(video.effective_solo_screen_crop(), SoloScreenCrop::Auto);
        assert_eq!(video.post_process_config().crop.mode, video.auto_crop);
        for mode in SoloScreenCrop::ALL {
            video.set_solo_screen_crop(mode);
            assert_eq!(super::video_key(&video), baseline);
        }
        video.toggle_solo_screen_crop();
        assert_eq!(video.effective_solo_screen_crop(), SoloScreenCrop::Off);
        video.toggle_solo_screen_crop();
        assert_eq!(
            video.effective_solo_screen_crop(),
            SoloScreenCrop::Split2pRight
        );
    }

    #[test]
    fn restore_preset_to_auto_recomputes_current_viewport_scale() {
        use crate::video_config::{PresetHistory, RenderResolution, ResolvedScale, VideoConfig};
        use crate::zoom_fill::AutoScaleController;
        use fn64_ui::couch::VisualPreset;

        let sha = "a".repeat(64);
        let mut video = VideoConfig {
            rom_sha: Some(sha.clone()),
            persist: false,
            ..VideoConfig::default()
        };
        let mut presets = PresetHistory::default();
        let mut auto_scale = AutoScaleController::default();

        // Start in Auto at 640x480 -> resolves to 2x.
        video.set_game_resolution(&sha, RenderResolution::Auto);
        let initial = auto_scale.commit_now((640, 480), (320, 240));
        video.set_auto_resolved_scale(initial.scale);
        assert_eq!(video.effective_scale(), ResolvedScale::X2);

        // Apply Original preset (forces 1x), then resize window to 1440x1080 while fixed.
        super::apply_visual_preset_choice(
            &mut presets,
            &mut video,
            &mut auto_scale,
            Some((640, 480)),
            (320, 240),
            Some(VisualPreset::Original),
        );
        assert_eq!(video.game_resolution(), RenderResolution::Native);
        assert_eq!(video.effective_scale(), ResolvedScale::X1);

        // Restoring returns to Auto AND immediately fits the new 1440x1080 viewport (4x).
        super::apply_visual_preset_choice(
            &mut presets,
            &mut video,
            &mut auto_scale,
            Some((1440, 1080)),
            (320, 240),
            None,
        );
        assert_eq!(video.game_resolution(), RenderResolution::Auto);
        assert_eq!(video.effective_scale(), ResolvedScale::X4);
    }

    #[test]
    fn toggling_latency_preset_preserves_explicit_and_cli_present_mode() {
        use crate::audio_config::{AudioConfig, LatencyPreset};
        use crate::present::{select_present_config, NegotiatedPresentMode};
        use crate::video_config::{PresentModePreference, VideoConfig};
        use fn64_ui::couch::LatencyPresetChoice;

        let dir = tempfile::tempdir().unwrap();
        let video = VideoConfig {
            present_mode: PresentModePreference::Mailbox,
            present_mode_override: Some(PresentModePreference::Immediate),
            config_dir_override: Some(dir.path().to_path_buf()),
            ..VideoConfig::default()
        };
        video.save();

        let mut audio = AudioConfig {
            config_dir_override: Some(dir.path().to_path_buf()),
            ..AudioConfig::default()
        };
        let controls = fn64_audio::AudioPresentationControls::new();

        for (choice, expected_preset, expected_latency) in [
            (LatencyPresetChoice::Low, LatencyPreset::Low, 1),
            (LatencyPresetChoice::Safe, LatencyPreset::Safe, 2),
        ] {
            let preset =
                super::apply_latency_preset_choice(&mut audio, Some(&controls), true, choice);
            assert_eq!(preset, expected_preset);
            assert_eq!(controls.latency_preset(), expected_preset.audio_preset());
            // Neither the CLI override nor the saved explicit present-mode may be clobbered.
            assert_eq!(
                video.present_mode_override,
                Some(PresentModePreference::Immediate)
            );
            assert_eq!(video.present_mode, PresentModePreference::Mailbox);
            let negotiated = select_present_config(
                &[
                    wgpu::PresentMode::Fifo,
                    wgpu::PresentMode::Mailbox,
                    wgpu::PresentMode::Immediate,
                ],
                preset,
                video.effective_present_mode(),
            );
            assert_eq!(negotiated.mode, NegotiatedPresentMode::Immediate);
            assert_eq!(negotiated.desired_maximum_frame_latency, expected_latency);
        }

        // Saved `[video] present-mode = "mailbox"` remains untouched on disk.
        let reloaded = VideoConfig::load_in(Some(dir.path()), None);
        assert_eq!(reloaded.present_mode, PresentModePreference::Mailbox);
    }

    #[test]
    fn ptt_clears_on_quick_drawer_overlay_and_chat_and_honors_release_while_ui_owns_input() {
        use super::LivePttState;
        use crate::input_map::InputConfig;
        use fn64_ui::couch::CouchCommand;
        use winit::keyboard::KeyCode;

        let mut cfg = InputConfig::default();
        cfg.persist = false;
        let mut ptt = LivePttState::default();

        // 1. Hold PTT during gameplay -> SetPushToTalk(true) emitted.
        let (handled, cmd) = ptt.on_key_event(&cfg, KeyCode::KeyV, true, false);
        assert!(handled);
        assert_eq!(cmd, Some(CouchCommand::SetPushToTalk(true)));
        assert!(ptt.key_held);

        // 2. Open Quick Drawer (UI takes input ownership) -> immediately releases PTT.
        assert_eq!(
            ptt.on_ui_took_input(false),
            Some(CouchCommand::SetPushToTalk(false))
        );
        assert!(!ptt.key_held);

        // 3. Release PTT while Quick Drawer is open -> stays cleared, no duplicate command.
        let (handled_up, cmd_up) = ptt.on_key_event(&cfg, KeyCode::KeyV, false, true);
        assert!(handled_up);
        assert_eq!(cmd_up, None);
        assert!(!ptt.key_held);

        // 4. Close Quick Drawer -> stays cleared (no latched hot mic).
        assert_eq!(ptt.sync_command(), None);
        assert!(!ptt.key_held);

        // 5. Even if key_held were true while UI owns input (e.g. overlay or chat),
        //    key-up ALWAYS clears key_held and emits SetPushToTalk(false).
        let (_, cmd2) = ptt.on_key_event(&cfg, KeyCode::KeyV, true, false);
        assert_eq!(cmd2, Some(CouchCommand::SetPushToTalk(true)));
        let (handled_force_up, cmd_force_up) = ptt.on_key_event(&cfg, KeyCode::KeyV, false, true);
        assert!(handled_force_up);
        assert_eq!(cmd_force_up, Some(CouchCommand::SetPushToTalk(false)));
        assert!(!ptt.key_held);

        // 6. Pressing PTT while UI owns input is ignored (does not activate mic).
        let (handled_blocked, cmd_blocked) = ptt.on_key_event(&cfg, KeyCode::KeyV, true, true);
        assert!(!handled_blocked);
        assert_eq!(cmd_blocked, None);
        assert!(!ptt.key_held);
    }

    #[test]
    fn ptt_keyboard_remap_intercepts_before_drawer_and_cancels_on_esc_close_overlay_and_blur() {
        use super::LivePttState;
        use crate::input_map::InputConfig;
        use winit::keyboard::KeyCode;

        let mut cfg = InputConfig::default();
        cfg.persist = false;
        let mut ptt = LivePttState::default();

        // Start keyboard PTT remap while Quick Drawer is open; pressing a
        // non-function key (KeyB) binds it ahead of Quick Drawer isolation.
        ptt.remap_mode = Some(false);
        let note = ptt
            .on_remap_key_press(&mut cfg, KeyCode::KeyB)
            .expect("keyboard PTT remap must intercept KeyB")
            .expect("binding message");
        assert!(note.contains("Bound Push-to-Talk key"), "{note}");
        assert_eq!(cfg.effective_ptt_key(), Some(KeyCode::KeyB));
        assert_eq!(ptt.remap_mode, None);

        // Pressing Esc while listening cancels without changing the binding.
        ptt.remap_mode = Some(false);
        let cancelled = ptt
            .on_remap_key_press(&mut cfg, KeyCode::Escape)
            .expect("Esc intercepted")
            .expect("cancel message");
        assert!(cancelled.contains("Cancelled"), "{cancelled}");
        assert_eq!(ptt.remap_mode, None);
        assert_eq!(cfg.effective_ptt_key(), Some(KeyCode::KeyB));

        // Closing the drawer / opening overlay / losing focus cancels listening cleanly.
        ptt.remap_mode = Some(false);
        assert!(ptt.cancel_remap());
        assert_eq!(ptt.remap_mode, None);
        assert_eq!(ptt.on_remap_key_press(&mut cfg, KeyCode::KeyM), None);
        assert_eq!(cfg.effective_ptt_key(), Some(KeyCode::KeyB));
    }
}

#[cfg(all(test, unix, not(fn64_game_linked)))]
mod tests {
    use super::{EngineChoice, EngineMode, NativeBuild, Restart};
    use crate::aot_manager::tests::{until, Bench, BUILT};
    use crate::aot_manager::{Phase, Shelved};
    use crate::aot_policy::{Play, Source};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn shelved(rom: &std::path::Path) -> Vec<Shelved> {
        vec![Shelved {
            path: rom.to_path_buf(),
            source: Source::Played,
        }]
    }

    #[test]
    fn the_drawer_builds_then_restarts_into_either_engine_and_a_match_refuses() {
        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let rom = bench.rom("a", 1);
        let mut native = NativeBuild {
            builds: bench.sharing_with_a_game(|| {}),
            changed: Arc::new(AtomicBool::new(true)),
            target: crate::aot_manager::EffectiveRomSource::BaseRom(rom.clone()),
            running: false,
            in_match: true,
            paths: crate::profile_paths::ProfilePaths::resolve(rom.parent()),
        };
        let choice = native.choose(EngineMode::LocalNativeAot);
        assert!(matches!(choice, EngineChoice::Build(_)), "{choice:?}");
        native.builds.shelve(shelved(&rom));
        until("built", || {
            native.builds.phase(&rom) == Some(Phase::TrialQueued)
        });
        let choice = native.choose(EngineMode::LocalNativeAot);
        assert!(matches!(choice, EngineChoice::Build(_)), "{choice:?}");

        let quiet = bench.without_a_game();
        let phase = |wanted| {
            // Each window reads where the game stands once.
            let window = bench.sharing_with_a_game(|| {});
            window.shelve(shelved(&rom));
            until("scan", || window.phase(&rom).is_some());
            assert_eq!(window.phase(&rom), Some(wanted));
        };
        quiet.shelve(shelved(&rom));
        until("tried", || quiet.phase(&rom) == Some(Phase::Ready));
        native.builds = quiet;
        for (running, other) in [
            (true, EngineMode::InstantPlay),
            (false, EngineMode::LocalNativeAot),
        ] {
            native.running = running;
            let before = native.builds.phase(&rom).unwrap();
            assert_eq!(native.choose(other), EngineChoice::Restart);
            assert!(native.prefer(other, &Restart::new(true)).is_err());
            phase(before);
            native.prefer(other, &Restart::new(false)).unwrap();
            phase(if running {
                Phase::Declined
            } else {
                Phase::Ready
            });
        }

        // Its compiler is gone, and it can still start.
        native.builds = bench.without_a_compiler();
        native.builds.shelve(shelved(&rom));
        until("scan", || native.builds.phase(&rom).is_some());
        assert_eq!(
            native.choose(EngineMode::LocalNativeAot),
            EngineChoice::Restart
        );

        // Another window's launch of it has crashed for the second time.
        bench.rule_out(&rom);
        assert_eq!(native.builds.phase(&rom), Some(Phase::Ready), "not known");
        let choice = native.choose(EngineMode::LocalNativeAot);
        assert!(matches!(choice, EngineChoice::Note(_)), "{choice:?}");
        assert!(matches!(native.builds.phase(&rom), Some(Phase::Failed(_))));
    }

    #[test]
    fn a_dropped_game_is_open_elsewhere_unless_it_is_this_one() {
        let bench = Bench::new("");
        let [played, other] = [("a", 1), ("b", 2)].map(|(name, fill)| bench.rom(name, fill));
        let native = NativeBuild {
            builds: bench.sharing_with_a_game(|| {}),
            changed: Arc::new(AtomicBool::new(true)),
            target: crate::aot_manager::EffectiveRomSource::BaseRom(played.clone()),
            running: false,
            in_match: false,
            paths: crate::profile_paths::ProfilePaths::resolve(played.parent()),
        };
        let [played, other] =
            [played, other].map(|rom| crate::aot_manager::rom_sha256(&rom).unwrap());
        assert!(
            !native.is_open_elsewhere(&other, Some(&played)),
            "nobody plays it"
        );
        let _locks = [&played, &other].map(|sha256| {
            let save = super::save_path_for_sha(native.paths.saves_dir(), sha256);
            crate::save_lock::SaveLock::acquire(&save).unwrap()
        });
        assert!(native.is_open_elsewhere(&other, Some(&played)));
        assert!(
            !native.is_open_elsewhere(&played, Some(&played)),
            "its own lock"
        );
    }

    #[test]
    fn a_build_of_another_game_is_a_running_build_until_it_ends() {
        for end in [
            "ready",
            "failure",
            "stop",
            "peer's stop",
            "switch",
            "peer's switch",
            "match",
        ] {
            let bench = Bench::new(&format!(
                "echo '{{\"schema\":\"fn64.aot-probe.stage.v1\",\"stage\":\"compiling\"}}'\n\
                 while [ -e $B/hold ] && [ ! -e $B/go ]; do sleep 0.01; done\n\
                 [ -e $B/fail ] && exit 3\ngame native\n{BUILT}"
            ));
            let [played, other] = [("a", 1), ("b", 2)].map(|(name, fill)| bench.rom(name, fill));
            let changed = Arc::new(AtomicBool::new(true));
            let notify = changed.clone();
            let native = NativeBuild {
                builds: bench.sharing_with_a_game(move || notify.store(true, Ordering::Release)),
                changed,
                target: crate::aot_manager::EffectiveRomSource::BaseRom(played.clone()),
                running: false,
                in_match: false,
                paths: crate::profile_paths::ProfilePaths::resolve(played.parent()),
            };
            let shelve = |roms: &[&std::path::PathBuf]| {
                let shelved = roms.iter().map(|rom| Shelved {
                    path: (*rom).clone(),
                    source: Source::Played,
                });
                native.builds.shelve(shelved.collect());
            };
            // Keeps the last answer, as the recorder does.
            let mut building = false;
            let mut until_building = |wanted: bool| {
                until(&format!("{end}: building is {wanted}"), || {
                    building = native.take_building().unwrap_or(building);
                    building == wanted
                });
            };
            shelve(&[&played]);
            until("built", || {
                native.builds.phase(&played) == Some(Phase::TrialQueued)
            });
            until_building(false);

            bench.touch("hold");
            shelve(&[&played, &other]);
            until("compiling", || {
                native.builds.phase(&other) == Some(Phase::Compiling)
            });
            assert_eq!(native.builds.phase(&played), Some(Phase::TrialQueued));
            until_building(true);

            let peer = bench.sharing_with_a_game(|| {});
            match end {
                "failure" => {
                    bench.touch("fail");
                    bench.touch("go");
                }
                "stop" => native.builds.stop(&other),
                "peer's stop" => peer.stop(&other),
                "switch" => native.builds.set_automatic(false).unwrap(),
                "peer's switch" => peer.set_automatic(false).unwrap(),
                "match" => native.builds.set_play(Play::Match),
                _ => bench.touch("go"),
            }
            until_building(false);
        }
    }

    #[test]
    fn focus_loss_and_modifiers_changed_clear_dropped_shift_left_even_with_dock_open() {
        use winit::event::{Modifiers, WindowEvent};
        use winit::keyboard::{KeyCode, ModifiersState};

        let config = crate::input_map::InputConfig::default();
        let mut pad = crate::input_map::PadState::new();
        let mut dock = crate::couch_dock::CouchDock::new(None);

        // Reproduce the macOS Cmd+Shift focus-steal bug: ShiftLeft presses N64 Z
        // (0x2000), focus is lost with no matching key-up, and the drawer must
        // neither consume Focused(false) nor leave Z latched.
        assert!(pad.apply(&config, KeyCode::ShiftLeft, true));
        assert_eq!(pad.resolve(), (crate::input_map::BTN_Z, 0, 0));

        let focus_lost = WindowEvent::Focused(false);
        assert!(
            !dock.on_window_event(&focus_lost, 1.0),
            "drawer must not consume Focused(false)"
        );
        assert_eq!(
            super::reconcile_pad_for_window_event(&mut pad, &config, &focus_lost),
            Some("focus-lost")
        );
        assert_eq!(pad.resolve(), (0, 0, 0));

        // Same when ShiftLeft key-up is dropped without focus loss and OS reports
        // ModifiersChanged with !shift.
        assert!(pad.apply(&config, KeyCode::ShiftLeft, true));
        assert_eq!(pad.resolve(), (crate::input_map::BTN_Z, 0, 0));

        let shift_held = WindowEvent::ModifiersChanged(Modifiers::from(ModifiersState::SHIFT));
        assert!(!dock.on_window_event(&shift_held, 1.0));
        assert_eq!(
            super::reconcile_pad_for_window_event(&mut pad, &config, &shift_held),
            None
        );
        assert_eq!(pad.resolve(), (crate::input_map::BTN_Z, 0, 0));

        let shift_released = WindowEvent::ModifiersChanged(Modifiers::from(ModifiersState::empty()));
        assert!(
            !dock.on_window_event(&shift_released, 1.0),
            "drawer must not consume ModifiersChanged"
        );
        assert_eq!(
            super::reconcile_pad_for_window_event(&mut pad, &config, &shift_released),
            Some("modifiers-synced")
        );
        assert_eq!(pad.resolve(), (0, 0, 0));
    }

    #[test]
    fn save_state_bindings_reflect_live_input_config_conflicts_and_recording_lock() {
        use crate::input_map::{InputConfig, N64Button, StickDir};
        use winit::keyboard::KeyCode;

        // Default config: both save/load hotkeys are active with no conflict note.
        let default = InputConfig::default();
        let resolved = super::resolve_save_state_bindings(&default, false, false);
        assert_eq!(resolved.save_key.as_deref(), Some("F5"));
        assert_eq!(resolved.load_key.as_deref(), Some("F9"));
        assert_eq!(resolved.note, None);

        // Instant Replay uses dedicated F10 and NEVER steals F9 Load State.
        let replay = super::resolve_save_state_bindings(&default, false, true);
        assert_eq!(replay.save_key.as_deref(), Some("F5"));
        assert_eq!(replay.load_key.as_deref(), Some("F9"));
        assert_eq!(replay.note, None);

        // Rebinding F5 to an N64 button unbinds Save hotkey and names the owning control.
        let mut rebound_save = default.clone();
        rebound_save.keyboard.insert(N64Button::A, KeyCode::F5);
        let resolved = super::resolve_save_state_bindings(&rebound_save, false, false);
        assert_eq!(resolved.save_key, None);
        assert_eq!(resolved.load_key.as_deref(), Some("F9"));
        assert_eq!(resolved.note.as_deref(), Some("F5 is bound to A"));

        // Rebinding F9 to a stick direction unbinds Load hotkey too.
        let mut rebound_both = rebound_save;
        rebound_both
            .keyboard_stick
            .insert(StickDir::Up, KeyCode::F9);
        let resolved = super::resolve_save_state_bindings(&rebound_both, false, false);
        assert_eq!(resolved.save_key, None);
        assert_eq!(resolved.load_key, None);
        assert_eq!(
            resolved.note.as_deref(),
            Some("F5 is bound to A; F9 is bound to Stick Up")
        );

        // Active flight recording disables both hotkeys honestly.
        let recording = super::resolve_save_state_bindings(&default, true, false);
        assert_eq!(recording.save_key, None);
        assert_eq!(recording.load_key, None);
        assert_eq!(
            recording.note.as_deref(),
            Some("Save/load hotkeys disabled while recording.")
        );
    }

    #[test]
    fn f3_save_state_binding_conflict_label_reads_active_per_game_profile() {
        use crate::input_map::{BindTarget, InputConfig, N64Button, StickDir};
        use winit::keyboard::KeyCode;

        let rom_a = "c".repeat(64);
        let rom_b = "d".repeat(64);
        let mut cfg = InputConfig::default();
        cfg.set_active_game(Some(rom_a.clone()));
        cfg.enable_active_game_profile();
        cfg.bind_key(BindTarget::Button(N64Button::B), KeyCode::F5);
        cfg.bind_key(BindTarget::Stick(StickDir::Left), KeyCode::F9);

        // Active ROM A sees exact per-game conflict labels (not generic "controller input").
        let resolved_a = super::resolve_save_state_bindings(&cfg, false, false);
        assert_eq!(resolved_a.save_key, None);
        assert_eq!(resolved_a.load_key, None);
        assert_eq!(
            resolved_a.note.as_deref(),
            Some("F5 is bound to B; F9 is bound to Stick Left")
        );

        // ROM B (no per-game profile) sees clean global F5/F9 with no conflict.
        cfg.set_active_game(Some(rom_b));
        let resolved_b = super::resolve_save_state_bindings(&cfg, false, false);
        assert_eq!(resolved_b.save_key.as_deref(), Some("F5"));
        assert_eq!(resolved_b.load_key.as_deref(), Some("F9"));
        assert_eq!(resolved_b.note, None);
    }

    #[test]
    fn f1_quick_drawer_isolates_local_pad_input_and_restores_on_close() {
        use crate::input_map::{InputConfig, PadState, BTN_A};
        use winit::keyboard::KeyCode;

        let config = InputConfig::default();
        let mut pad = PadState::new();
        assert!(pad.apply(&config, KeyCode::KeyX, true));
        let held = pad.resolve();
        assert_eq!(held, (BTN_A, 0, 0));

        let mut dock = crate::couch_dock::CouchDock::new(None);
        assert!(!dock.quick_visible());
        assert_eq!(
            super::gate_game_pad_input(false, dock.quick_visible(), held),
            held,
            "local pad passes through to gameplay while Quick Drawer is closed"
        );

        // Opening the floating F1 Quick Drawer zeroes local pad input even when
        // the legacy overlay is closed.
        assert!(dock.toggle_quick_drawer());
        assert!(dock.quick_visible());
        assert_eq!(
            super::gate_game_pad_input(false, dock.quick_visible(), held),
            (0, 0, 0),
            "floating F1 Quick Drawer must isolate local pad input from gameplay"
        );

        // Closing the Quick Drawer (via toggle or gamepad B) restores normal pad pass-through.
        assert!(!dock.toggle_quick_drawer());
        assert!(!dock.quick_visible());
        assert_eq!(
            super::gate_game_pad_input(false, dock.quick_visible(), held),
            held,
            "closing Quick Drawer must restore local pad input"
        );
    }
}

#[cfg(test)]
mod dual_input_isolation_tests {
    use super::{
        apply_controller_studio_command, auto_save_block_reason,
        should_toggle_quick_drawer_for_pad_press, ActiveInputDeviceTracker,
        AutoSaveScreenshotAction, AutoSaveScreenshotHook, GameInputIsolationState, Gamepads,
        LastInputDevice, NoopAutoSaveScreenshotHook, NoopRemapCaptureHook, RemapCaptureHook,
    };
    use crate::gamepad::database::ControllerFamily;
    use crate::input_map::{InputConfig, BTN_A, BTN_B, BTN_Z};
    use fn64_ui::couch::InputGlyphSet;
    use std::time::{Duration, Instant};
    use winit::keyboard::KeyCode;

    #[test]
    fn isolation_gate_blocks_all_leaks_across_modals_drawers_chat_and_remap_then_restores() {
        let kb = (BTN_A | BTN_Z, 40, -20);
        let gp = (BTN_B, -68, 68);

        // Clean gameplay: both keyboard and gamepad pass through.
        let clean = GameInputIsolationState::default();
        assert!(!clean.blocks_keyboard());
        assert!(!clean.blocks_gamepad());
        assert!(!clean.blocks_mouse_capture());
        assert_eq!(clean.merge(kb, gp), (BTN_A | BTN_Z | BTN_B, -68, 68));

        // Legacy settings overlay, Quick Drawer, FTUE/Join modal, and remap capture
        // block BOTH keyboard and gamepad inputs completely.
        for state in [
            GameInputIsolationState {
                overlay_open: true,
                ..Default::default()
            },
            GameInputIsolationState {
                quick_drawer_open: true,
                ..Default::default()
            },
            GameInputIsolationState {
                modal_or_ftue_open: true,
                ..Default::default()
            },
            GameInputIsolationState {
                remap_listening: true,
                ..Default::default()
            },
        ] {
            assert!(state.blocks_keyboard(), "{state:?}");
            assert!(state.blocks_gamepad(), "{state:?}");
            assert!(state.blocks_mouse_capture(), "{state:?}");
            assert_eq!(state.merge(kb, gp), (0, 0, 0), "{state:?}");
        }

        // Focused chat TextEdit inside docked drawer blocks keyboard and mouse capture
        // without leaking keystrokes into the N64 guest.
        let chat = GameInputIsolationState {
            chat_text_focused: true,
            ..Default::default()
        };
        assert!(chat.blocks_keyboard());
        assert!(chat.blocks_mouse_capture());
        assert_eq!(chat.gate_keyboard(kb), (0, 0, 0));
        assert_eq!(chat.merge(kb, (0, 0, 0)), (0, 0, 0));

        // Closing all UI restores clean pass-through immediately.
        assert_eq!(clean.merge(kb, (0, 0, 0)), kb);
    }

    #[test]
    fn active_input_device_tracker_switches_single_device_glyph_sets_dynamically() {
        let mut tracker = ActiveInputDeviceTracker::default();
        assert_eq!(tracker.last_device(), LastInputDevice::KeyboardMouse);
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::KeyboardMouse);

        // Connecting P1 without pressing anything keeps KeyboardMouse active.
        tracker.sync_p1_family(Some(ControllerFamily::ClassicSixButton));
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::KeyboardMouse);

        // Gamepad activity switches immediately to P1's hardware glyph set.
        for (family, expected) in [
            (ControllerFamily::ClassicSixButton, InputGlyphSet::ClassicSixButton),
            (ControllerFamily::ShapeButtons, InputGlyphSet::ShapeButtons),
            (ControllerFamily::StandardAbxy, InputGlyphSet::StandardAbxy),
            (ControllerFamily::DualStickInvertedAbxy, InputGlyphSet::StandardAbxy),
            (ControllerFamily::Generic, InputGlyphSet::StandardAbxy),
        ] {
            tracker.on_gamepad_activity(Some(family));
            assert_eq!(tracker.last_device(), LastInputDevice::Gamepad);
            assert_eq!(tracker.active_glyph_set(), expected);
        }

        // Real pointer movement switches immediately back to KeyboardMouse,
        // while sub-pixel jitter does not flip device mode.
        assert!(tracker.on_cursor_moved(100.0, 100.0));
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::KeyboardMouse);

        tracker.on_gamepad_activity(Some(ControllerFamily::ShapeButtons));
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::ShapeButtons);
        assert!(!tracker.on_cursor_moved(100.5, 100.5));
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::ShapeButtons);
        assert!(tracker.on_cursor_moved(105.0, 100.0));
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::KeyboardMouse);

        // Disconnecting P1 while in Gamepad mode falls back cleanly to KeyboardMouse.
        tracker.on_gamepad_activity(Some(ControllerFamily::ClassicSixButton));
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::ClassicSixButton);
        tracker.sync_p1_family(None);
        assert_eq!(tracker.last_device(), LastInputDevice::KeyboardMouse);
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::KeyboardMouse);
    }

    #[test]
    fn guide_button_toggles_quick_drawer_except_during_recording_and_hooks_stay_intact() {
        assert!(should_toggle_quick_drawer_for_pad_press(
            Some(gilrs::Button::Mode),
            false
        ));
        assert!(!should_toggle_quick_drawer_for_pad_press(
            Some(gilrs::Button::Mode),
            true
        ));
        assert!(!should_toggle_quick_drawer_for_pad_press(
            Some(gilrs::Button::South),
            false
        ));
        assert!(!should_toggle_quick_drawer_for_pad_press(None, false));

        // Verify RemapCaptureHook & AutoSaveScreenshotHook seams remain intact.
        let mut cfg = InputConfig::default();
        let mut remap = NoopRemapCaptureHook;
        assert!(!remap.is_listening());
        assert!(!remap.on_key_press(&mut cfg, KeyCode::KeyA));
        assert!(!remap.on_pad_press(&mut cfg, gilrs::Button::South));
        assert!(!remap.poll(Instant::now()));

        let mut autosave = NoopAutoSaveScreenshotHook;
        assert_eq!(
            autosave.on_periodic_tick(Instant::now(), false),
            AutoSaveScreenshotAction::None
        );
        assert_eq!(autosave.on_exit(false), AutoSaveScreenshotAction::None);
        assert_eq!(
            autosave.on_screenshot_hotkey(&cfg, KeyCode::F12),
            AutoSaveScreenshotAction::None
        );
    }

    #[test]
    fn f12_screenshot_respects_effective_screenshot_key_and_writes_background_png_toast() {
        use crate::input_map::{BindTarget, N64Button};
        use crate::screenshot::AutoSaveScreenshotController;

        let mut cfg = InputConfig {
            persist: false,
            ..InputConfig::default()
        };
        let mut controller = AutoSaveScreenshotController::new(true);

        // 1. Default unbound F12 triggers screenshot through WindowApp's hook adapter.
        assert_eq!(
            AutoSaveScreenshotHook::on_screenshot_hotkey(&mut controller, &cfg, KeyCode::F12),
            AutoSaveScreenshotAction::CaptureScreenshot
        );

        // 2. Binding F12 to an N64 control suppresses the screenshot hotkey even
        //    though raw `cfg.screenshot_key` stays `Some(KeyCode::F12)`.
        cfg.bind_key(BindTarget::Button(N64Button::A), KeyCode::F12);
        assert_eq!(cfg.screenshot_key, Some(KeyCode::F12));
        assert_eq!(cfg.effective_screenshot_key(), None);
        assert_eq!(
            AutoSaveScreenshotHook::on_screenshot_hotkey(&mut controller, &cfg, KeyCode::F12),
            AutoSaveScreenshotAction::None
        );

        // 3. Rebinding to an unbound key (F10) fires cleanly; reserved F1 never fires.
        cfg.screenshot_key = Some(KeyCode::F10);
        assert_eq!(
            AutoSaveScreenshotHook::on_screenshot_hotkey(&mut controller, &cfg, KeyCode::F10),
            AutoSaveScreenshotAction::CaptureScreenshot
        );
        cfg.screenshot_key = Some(KeyCode::F1);
        assert_eq!(
            AutoSaveScreenshotHook::on_screenshot_hotkey(&mut controller, &cfg, KeyCode::F1),
            AutoSaveScreenshotAction::None
        );

        // 4. Background PNG capture writes a real lossless PNG and emits a toast.
        let dir = tempfile::tempdir().unwrap();
        let rgba = vec![0xAAu8; 4 * 4 * 4];
        let file = controller.enqueue_capture(dir.path().to_path_buf(), 4, 4, rgba, true);
        let toast = controller
            .wait_toast(Duration::from_secs(5))
            .expect("background screenshot worker must emit completion toast");
        assert!(!toast.failed, "unexpected failure toast: {toast:?}");
        assert_eq!(toast.text, format!("Screenshot saved: {file}"));
        assert!(dir.path().join(&file).is_file());

        // 5. Periodic + clean-exit auto-save hooks fire offline and stay blocked online.
        let t0 = Instant::now();
        assert_eq!(
            AutoSaveScreenshotHook::on_periodic_tick(&mut controller, t0, false),
            AutoSaveScreenshotAction::None
        );
        assert_eq!(
            AutoSaveScreenshotHook::on_periodic_tick(
                &mut controller,
                t0 + crate::save_states::AUTO_SAVE_INTERVAL,
                false,
            ),
            AutoSaveScreenshotAction::TriggerAutoSave
        );
        assert_eq!(
            AutoSaveScreenshotHook::on_periodic_tick(
                &mut controller,
                t0 + crate::save_states::AUTO_SAVE_INTERVAL * 2,
                true,
            ),
            AutoSaveScreenshotAction::None
        );
        assert_eq!(
            AutoSaveScreenshotHook::on_exit(&mut controller, false),
            AutoSaveScreenshotAction::TriggerAutoSave
        );
        assert_eq!(
            AutoSaveScreenshotHook::on_exit(&mut controller, true),
            AutoSaveScreenshotAction::None
        );
    }

    #[test]
    fn controller_studio_commands_roundtrip_and_persist_to_input_toml() {
        use crate::gamepad::InteractiveRemapCapture;
        use crate::input_map::N64Button;
        use fn64_ui::couch::{ControllerPreset, CouchCommand};

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        let mut gamepads = Gamepads::new();
        let mut remap = InteractiveRemapCapture::new();
        let now = Instant::now();

        // 1. Apply ClassicSixButton preset via window.rs handler -> persists.
        assert_eq!(
            apply_controller_studio_command(
                &CouchCommand::SelectControllerPreset(ControllerPreset::ClassicSixButton),
                &mut cfg,
                &mut gamepads,
                &mut remap,
                true,
                now,
            ),
            None
        );
        assert_eq!(
            cfg.effective_controller_preset(),
            ControllerPreset::ClassicSixButton
        );

        // 2. Interactive keyboard remap via BeginButtonRemap + RemapCaptureHook::on_key_press.
        assert_eq!(
            apply_controller_studio_command(
                &CouchCommand::BeginButtonRemap(fn64_ui::N64Button::A),
                &mut cfg,
                &mut gamepads,
                &mut remap,
                false,
                now,
            ),
            None
        );
        assert!(RemapCaptureHook::is_listening(&remap));
        assert!(RemapCaptureHook::on_key_press(
            &mut remap,
            &mut cfg,
            KeyCode::KeyV
        ));
        assert!(!RemapCaptureHook::is_listening(&remap));
        assert_eq!(cfg.keyboard.get(&N64Button::A), Some(&KeyCode::KeyV));

        // 3. Interactive gamepad remap binds Button::East (B) without cancelling.
        assert_eq!(
            apply_controller_studio_command(
                &CouchCommand::BeginButtonRemap(fn64_ui::N64Button::Z),
                &mut cfg,
                &mut gamepads,
                &mut remap,
                true,
                now,
            ),
            None
        );
        assert!(RemapCaptureHook::on_pad_press(
            &mut remap,
            &mut cfg,
            gilrs::Button::East
        ));
        assert_eq!(cfg.gamepad.get(&N64Button::Z), Some(&gilrs::Button::East));

        // 4. Deadzone and rumble toggle round-trip and apply live to Gamepads.
        apply_controller_studio_command(
            &CouchCommand::SetStickDeadzonePercent(21),
            &mut cfg,
            &mut gamepads,
            &mut remap,
            true,
            now,
        );
        apply_controller_studio_command(
            &CouchCommand::SetRumbleEnabled(false),
            &mut cfg,
            &mut gamepads,
            &mut remap,
            true,
            now,
        );
        assert_eq!(cfg.effective_deadzone_percent(), 21);
        assert!(!cfg.effective_rumble_enabled());
        assert!(!gamepads.rumble_policy().enabled);

        // 5. Reload from disk and verify every setting persisted cleanly.
        let reloaded = InputConfig::load_in(Some(dir.path()));
        assert_eq!(
            reloaded.effective_controller_preset(),
            ControllerPreset::ClassicSixButton
        );
        assert_eq!(reloaded.keyboard.get(&N64Button::A), Some(&KeyCode::KeyV));
        assert_eq!(
            reloaded.gamepad.get(&N64Button::Z),
            Some(&gilrs::Button::East)
        );
        assert_eq!(reloaded.effective_deadzone_percent(), 21);
        assert!(!reloaded.effective_rumble_enabled());
    }

    #[test]
    fn auto_save_and_auto_load_are_suppressed_while_recording_handle_is_active() {
        use crate::screenshot::AutoSaveScreenshotController;
        use std::sync::Arc;

        let live_recording = Arc::new(());
        let weak_recording = Arc::downgrade(&live_recording);
        let mut controller = AutoSaveScreenshotController::new(true);
        let t0 = Instant::now();

        // Anchor periodic scheduler offline with no recording active.
        assert_eq!(auto_save_block_reason(false, false), None);
        assert_eq!(
            AutoSaveScreenshotHook::on_periodic_tick(&mut controller, t0, false),
            AutoSaveScreenshotAction::None
        );

        // While the recording handle is alive, both periodic/exit auto-save and
        // load-auto are blocked so active recordings are never ended early.
        let recording_active = weak_recording.strong_count() != 0;
        assert!(recording_active);
        assert_eq!(
            auto_save_block_reason(false, recording_active),
            Some("Auto-save is disabled while recording.")
        );
        assert_eq!(
            AutoSaveScreenshotHook::on_periodic_tick(
                &mut controller,
                t0 + crate::save_states::AUTO_SAVE_INTERVAL,
                recording_active,
            ),
            AutoSaveScreenshotAction::None
        );
        assert_eq!(
            AutoSaveScreenshotHook::on_exit(&mut controller, recording_active),
            AutoSaveScreenshotAction::None
        );

        // Online matches continue to block even when recording is inactive.
        assert_eq!(
            auto_save_block_reason(true, false),
            Some("Auto-save is disabled during online matches.")
        );

        // Once the recording finishes and drops its live handle, offline
        // periodic and clean-exit auto-save resume cleanly.
        drop(live_recording);
        let recording_active = weak_recording.strong_count() != 0;
        assert!(!recording_active);
        assert_eq!(auto_save_block_reason(false, recording_active), None);
        assert_eq!(
            AutoSaveScreenshotHook::on_periodic_tick(
                &mut controller,
                t0 + crate::save_states::AUTO_SAVE_INTERVAL,
                recording_active,
            ),
            AutoSaveScreenshotAction::TriggerAutoSave
        );
        assert_eq!(
            AutoSaveScreenshotHook::on_exit(&mut controller, recording_active),
            AutoSaveScreenshotAction::TriggerAutoSave
        );
    }
}

#[derive(Default)]
struct OverwriteConfirmation(Option<(StateSlot, std::time::SystemTime, Instant)>);

impl OverwriteConfirmation {
    fn allow(
        &mut self,
        slot: StateSlot,
        occupied: Option<std::time::SystemTime>,
        now: Instant,
    ) -> bool {
        let previous = self.0.take();
        let Some(saved) = occupied else { return true };
        if previous.is_some_and(|(target, revision, at)| {
            target == slot && revision == saved && now.duration_since(at) < Duration::from_secs(5)
        }) {
            return true;
        }
        self.0 = Some((slot, saved, now));
        false
    }
}

#[test]
fn overwrite_requires_two_requests_for_the_same_revision_in_time() {
    let mut confirm = OverwriteConfirmation::default();
    let at = Instant::now();
    let saved = std::time::SystemTime::now();
    assert!(confirm.allow(StateSlot::One, None, at));
    assert!(!confirm.allow(StateSlot::One, Some(saved), at));
    assert!(!confirm.allow(StateSlot::Two, Some(saved), at));
    assert!(!confirm.allow(StateSlot::Two, Some(saved + Duration::from_secs(1)), at));
    let later = at + Duration::from_secs(6);
    assert!(!confirm.allow(StateSlot::Two, Some(saved), later));
    assert!(confirm.allow(StateSlot::Two, Some(saved), later));
    assert!(!confirm.allow(StateSlot::Two, Some(saved), later));
}

#[cfg(test)]
mod return_to_library_tests {
    use super::*;
    use crate::emulation_session::CommandPoll;

    fn test_window_app(
        census_armed: bool,
        netplay_active: bool,
        standalone: bool,
    ) -> (
        WindowApp,
        std::sync::mpsc::Receiver<&'static str>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().to_path_buf();
        let (leave_tx, leave_rx) = std::sync::mpsc::channel();
        let waker: crate::emulation_session::Waker = Arc::new(|_| {});
        let screenshot_dir = config_dir.join("screenshots");
        let session = EmuSession::spawn(waker, move |mut endpoint| {
            endpoint.announce_ready(ReadyInfo {
                #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
                recording: std::sync::Weak::new(),
                title: "Test Game".to_owned(),
                save_chip: "None".to_owned(),
                save_states: SaveStateBoard::default(),
                icon_rgba: Vec::new(),
                video: crate::video_config::VideoConfig::default(),
                audio: crate::audio_config::AudioConfig::default(),
                config_dir_override: Some(config_dir),
                title_settings: None,
                audio_controls: None,
                active_renderer: "reference",
                engine: diagnostics_export::Engine::Dynamic,
                screenshot_dir,
                census_armed,
                needs_every_presentation: false,
                netplay_active,
                debug_ui_enabled: false,
                debug_telemetry: None,
                netplay_relay_url: String::new(),
                mod_profile_pinned: false,
            });
            loop {
                match endpoint.wait_command() {
                    CommandPoll::Command(EmuCommand::Leave { path, .. }) => {
                        let _ = leave_tx.send(path);
                    }
                    CommandPoll::Command(EmuCommand::Shutdown { .. })
                    | CommandPoll::Disconnected => break,
                    CommandPoll::Command(_) | CommandPoll::Idle => {}
                }
            }
            ExitReport {
                exit_code: Some(0),
                #[cfg(not(fn64_game_linked))]
                observed_plan_updated: false,
                guest_crash: None,
                perf_summary: crate::runtime_log::SessionPerfSummary::default(),
            }
        })
        .expect("spawn test session");
        let ready = session.wait_ready().expect("ready");
        let mut app = WindowApp::new(
            session,
            ready,
            false,
            None,
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            None,
        );
        app.standalone = standalone;
        (app, leave_rx, dir)
    }

    #[test]
    fn couch_return_to_library_sets_relaunch_flag_and_ordinary_close_does_not() {
        let (mut app, leave_rx, _dir) = test_window_app(false, false, false);
        assert!(!app.return_to_library_requested());

        app.apply_couch_command(CouchCommand::ReturnToLibrary);
        assert!(app.return_to_library_requested());
        assert!(!app.restart_requested());
        assert_eq!(
            leave_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("leave command"),
            "return-to-library"
        );

        // If the game refuses to leave (unsaved progress), return-to-library is cleared.
        app.show_why_the_game_stays();
        assert!(!app.return_to_library_requested());

        // Ordinary window close must NOT request return-to-library.
        app.close("window-close");
        assert!(!app.return_to_library_requested());
        assert_eq!(
            leave_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("window-close leave"),
            "window-close"
        );
        let _ = app.finish();
    }

    #[test]
    fn couch_return_to_library_does_not_reopen_home_when_census_standalone_or_online() {
        // census_armed ignores Quit to Library completely.
        let (mut census_app, census_rx, _dir1) = test_window_app(true, false, false);
        census_app.apply_couch_command(CouchCommand::ReturnToLibrary);
        assert!(!census_app.return_to_library_requested());
        assert!(census_rx.try_recv().is_err());
        let _ = census_app.finish();

        // --standalone closes cleanly without reopening Home.
        let (mut standalone_app, standalone_rx, _dir2) = test_window_app(false, false, true);
        standalone_app.apply_couch_command(CouchCommand::ReturnToLibrary);
        assert!(!standalone_app.return_to_library_requested());
        assert_eq!(
            standalone_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("standalone leave"),
            "return-to-library"
        );
        let _ = standalone_app.finish();

        // Active online matches close cleanly without opening a duplicate Home.
        let (mut online_app, online_rx, _dir3) = test_window_app(false, true, false);
        online_app.apply_couch_command(CouchCommand::ReturnToLibrary);
        assert!(!online_app.return_to_library_requested());
        assert_eq!(
            online_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("online leave"),
            "return-to-library"
        );
        let _ = online_app.finish();
    }
}

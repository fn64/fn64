//! Shell adapter for [`fn64_ui::Overlay`].
//!
//! Translates `fn64-shell`'s live [`InputConfig`], [`VideoConfig`],
//! [`Gamepads`], and widescreen state into immutable [`fn64_ui::UiSnapshot`]s,
//! dispatches the resulting [`fn64_ui::UiCommand`]s back onto the shell's
//! state/persistence layer, and composites the overlay over the presented game
//! surface via [`Presenter`].

use crate::gamepad::Gamepads;
use crate::input_map::{BindTarget, InputConfig, N64Button, StickDir};
use crate::present::{PresentError, PresentOutcome, Presenter};
use crate::video_config::{
    AntiAliasing, CameraAspect, CrtMode, DisplayFilter, FrameRateTarget, HdrMode,
    MotionInterpolation, MsaaMode, RemasterLightingMode, RenderResolution, SpriteFilter,
    UpscaleStyle, VideoConfig,
};
use std::ops::{Deref, DerefMut};
use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

/// Resolves a winit keyboard event to its `KeyCode`, falling back to
/// `logical_key` for shell function/control keys when a virtual/remote or
/// platform keyboard reports `PhysicalKey::Unidentified`.
pub(crate) fn resolve_shell_key(physical: PhysicalKey, logical: &Key) -> Option<KeyCode> {
    if let PhysicalKey::Code(code) = physical {
        return Some(code);
    }
    match logical {
        Key::Named(NamedKey::F1) => Some(KeyCode::F1),
        Key::Named(NamedKey::F2) => Some(KeyCode::F2),
        Key::Named(NamedKey::F3) => Some(KeyCode::F3),
        Key::Named(NamedKey::F4) => Some(KeyCode::F4),
        Key::Named(NamedKey::F5) => Some(KeyCode::F5),
        Key::Named(NamedKey::F6) => Some(KeyCode::F6),
        Key::Named(NamedKey::F9) => Some(KeyCode::F9),
        Key::Named(NamedKey::F10) => Some(KeyCode::F10),
        Key::Named(NamedKey::F11) => Some(KeyCode::F11),
        Key::Named(NamedKey::Escape) => Some(KeyCode::Escape),
        _ => None,
    }
}

pub use fn64_ui::{
    Capture, ControllerVisualizerState, DebugSnapshot, HudReadout, InputVisualizerPosition,
    InputVisualizerSnapshot, NetplayMode, NetplaySnapshot, NetplayStatus, Tab,
};

/// Shell-owned editable Netplay Host/Join tab state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetplayLobbyState {
    pub mode: NetplayMode,
    pub status: NetplayStatus,
    pub room_code: String,
    pub direct_addr: String,
    pub relay_url: String,
    pub input_delay_polls: u8,
    pub rtt_ms: Option<u32>,
    pub peer_count: usize,
    pub host_owns_p1: bool,
    pub spectator_replay: bool,
    pub desync_ordinal: Option<u64>,
    pub status_detail: Option<String>,
    pub cli_session_active: bool,
}

const OVERLAY_NETPLAY_COUCH_GUIDANCE: &str = "Use the Home window's Multiplayer tab to host or join online rooms, and press F1 in-game to open the Couch Room drawer.";

impl NetplayLobbyState {
    pub fn new(relay_url: String) -> Self {
        Self {
            mode: NetplayMode::RelayRoom,
            status: NetplayStatus::Idle,
            room_code: "A2B3C4".to_owned(),
            direct_addr: "127.0.0.1:8788".to_owned(),
            relay_url,
            input_delay_polls: 2,
            rtt_ms: None,
            peer_count: 0,
            host_owns_p1: true,
            spectator_replay: false,
            desync_ordinal: None,
            status_detail: Some(OVERLAY_NETPLAY_COUCH_GUIDANCE.to_owned()),
            cli_session_active: false,
        }
    }

    pub fn mark_cli_session_active(&mut self) {
        self.cli_session_active = true;
        self.status = NetplayStatus::Connected;
        self.status_detail = Some(
            "CLI --netplay-* lockstep session active; overlay lobby controls are locked."
                .to_owned(),
        );
    }

    pub fn snapshot(&self) -> NetplaySnapshot<'_> {
        NetplaySnapshot {
            mode: self.mode,
            status: self.status,
            room_code: &self.room_code,
            direct_addr: &self.direct_addr,
            relay_url: &self.relay_url,
            input_delay_polls: self.input_delay_polls,
            rtt_ms: self.rtt_ms,
            peer_count: self.peer_count,
            host_owns_p1: self.host_owns_p1,
            spectator_replay: self.spectator_replay,
            desync_ordinal: self.desync_ordinal,
            status_detail: self.status_detail.as_deref(),
            locked: self.cli_session_active,
        }
    }

    pub fn apply_ui_command(&mut self, cmd: &fn64_ui::UiCommand) {
        let locked_msg =
            "CLI --netplay-* lockstep session active; overlay lobby controls are locked.";
        match cmd {
            fn64_ui::UiCommand::NetplaySetMode(_)
            | fn64_ui::UiCommand::NetplaySetRoomCode(_)
            | fn64_ui::UiCommand::NetplaySetDirectAddr(_)
            | fn64_ui::UiCommand::NetplaySetRelayUrl(_)
            | fn64_ui::UiCommand::NetplaySetDelayPolls(_)
            | fn64_ui::UiCommand::NetplaySetSpectatorReplay(_)
                if self.cli_session_active =>
            {
                eprintln!("[fn64-netplay] ignoring {cmd:?}: {locked_msg}");
                self.status_detail = Some(locked_msg.to_owned());
            }
            fn64_ui::UiCommand::NetplaySetMode(mode) => self.mode = *mode,
            fn64_ui::UiCommand::NetplaySetRoomCode(code) => self.room_code = code.clone(),
            fn64_ui::UiCommand::NetplaySetDirectAddr(addr) => self.direct_addr = addr.clone(),
            fn64_ui::UiCommand::NetplaySetRelayUrl(url) => self.relay_url = url.clone(),
            fn64_ui::UiCommand::NetplaySetDelayPolls(polls) => {
                self.input_delay_polls = (*polls).clamp(1, 10);
            }
            fn64_ui::UiCommand::NetplaySetSpectatorReplay(enabled) => {
                self.spectator_replay = *enabled;
            }
            fn64_ui::UiCommand::NetplayHost
            | fn64_ui::UiCommand::NetplayJoin
            | fn64_ui::UiCommand::NetplayDisconnect
            | fn64_ui::UiCommand::NetplaySwapPortOwnership
            | fn64_ui::UiCommand::NetplayExportDesyncReplay => {
                if self.cli_session_active {
                    eprintln!("[fn64-netplay] ignoring {cmd:?}: {locked_msg}");
                    self.status_detail = Some(locked_msg.to_owned());
                } else {
                    self.status = NetplayStatus::Idle;
                    self.peer_count = 0;
                    self.rtt_ms = None;
                    self.status_detail = Some(OVERLAY_NETPLAY_COUCH_GUIDANCE.to_owned());
                }
            }
            _ => {}
        }
    }
}

/// Opt-in Debug tab actions forwarded from the UI layer to the host / emulation
/// thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugCommand {
    ToggleFlightRecording,
    CaptureStateDigest,
    ExportBugReportBundle,
    ToggleTextureDump,
}

/// Live game & accessory context passed from the running game window into
/// [`Overlay::render_over`] so the in-game Controls Side Rail always displays
/// the real game title and live saved/active Port 1 accessory.
#[derive(Debug, Clone, Copy)]
pub struct OverlayControlsContext<'a> {
    pub game_title: Option<&'a str>,
    pub saved_p1_accessory: fn64_ui::couch::P1AccessoryChoice,
    pub active_p1_accessory: fn64_ui::couch::P1AccessoryChoice,
    pub pak_locked_reason: Option<&'a str>,
}

impl Default for OverlayControlsContext<'_> {
    fn default() -> Self {
        Self {
            game_title: None,
            saved_p1_accessory: fn64_ui::couch::P1AccessoryChoice::RumblePak,
            active_p1_accessory: fn64_ui::couch::P1AccessoryChoice::RumblePak,
            pak_locked_reason: None,
        }
    }
}

/// Shell-side wrapper around [`fn64_ui::Overlay`], keeping one source of truth
/// for overlay state while providing shell-specific `render_over` and capture
/// helpers.
pub struct Overlay {
    inner: fn64_ui::Overlay,
    drawn_stick: ((f32, f32), fn64_ui::StickCalibration),
    restart_requested: bool,
    diagnostic_requested: bool,
    pub diagnostics: crate::diagnostics_export::Export,
    simulation_locked: bool,
    debug_commands: Vec<DebugCommand>,
    netplay_lobby: NetplayLobbyState,
    motion_active: bool,
    motion_inactive_reason: Option<String>,
    selected_control_port: usize,
    control_status_notice: Option<String>,
    controls_game_title: Option<String>,
    controls_saved_pak: fn64_ui::couch::P1AccessoryChoice,
    controls_active_pak: fn64_ui::couch::P1AccessoryChoice,
    controls_pak_locked_reason: Option<String>,
    pending_pak_choice: Option<fn64_ui::couch::P1AccessoryChoice>,
    pending_pak_restart: bool,
    controls_draft_snapshot: Option<InputConfig>,
    /// The latest pad press means Back on the pad it came from.
    pad_press_is_back: bool,
}

impl Default for Overlay {
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for Overlay {
    type Target = fn64_ui::Overlay;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for Overlay {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl Overlay {
    pub fn new() -> Self {
        Self::with_relay_url(crate::cli::DEFAULT_RELAY_URL.to_owned())
    }

    pub fn with_relay_url(relay_url: String) -> Self {
        Self {
            inner: fn64_ui::Overlay::new(),
            drawn_stick: Default::default(),
            restart_requested: false,
            diagnostic_requested: false,
            diagnostics: Default::default(),
            simulation_locked: false,
            debug_commands: Vec::new(),
            netplay_lobby: NetplayLobbyState::new(relay_url),
            motion_active: false,
            motion_inactive_reason: None,
            selected_control_port: 0,
            control_status_notice: None,
            controls_game_title: None,
            controls_saved_pak: fn64_ui::couch::P1AccessoryChoice::RumblePak,
            controls_active_pak: fn64_ui::couch::P1AccessoryChoice::RumblePak,
            controls_pak_locked_reason: None,
            pending_pak_choice: None,
            pending_pak_restart: false,
            controls_draft_snapshot: None,
            pad_press_is_back: false,
        }
    }

    /// Update live game title and Port 1 accessory context displayed inside the
    /// in-game Controls Side Rail.
    pub fn set_controls_context(&mut self, ctx: OverlayControlsContext<'_>) {
        self.controls_game_title = ctx.game_title.map(str::to_owned);
        self.controls_saved_pak = ctx.saved_p1_accessory;
        self.controls_active_pak = ctx.active_p1_accessory;
        self.controls_pak_locked_reason = ctx.pak_locked_reason.map(str::to_owned);
    }

    /// Take a pending Port 1 accessory change requested from Controls UI.
    pub fn take_pending_pak_choice(&mut self) -> Option<fn64_ui::couch::P1AccessoryChoice> {
        self.pending_pak_choice.take()
    }

    /// Take a pending restart-for-Pak request triggered from Controls UI.
    pub fn take_pending_pak_restart(&mut self) -> bool {
        std::mem::take(&mut self.pending_pak_restart)
    }

    /// True when the Controls UI is awaiting any raw gamepad button press.
    pub fn controls_awaiting_raw_pad_input(&self) -> bool {
        matches!(self.inner.capture, Some(fn64_ui::Capture::Pad(_)))
            || self.inner.controls_awaiting_physical_button()
    }

    /// Update the truthful live Smooth 3D motion status displayed in the Video tab.
    pub fn set_motion_status(&mut self, active: bool, inactive_reason: Option<&str>) {
        self.motion_active = active;
        self.motion_inactive_reason = inactive_reason.map(str::to_owned);
    }

    /// Prevent mid-session edits to simulation-scoped settings and restarts
    /// while a lockstep netplay session is active.
    pub fn lock_simulation_settings(&mut self) {
        self.simulation_locked = true;
        self.netplay_lobby.mark_cli_session_active();
    }

    /// True if the player clicked "Restart now" on the pending-restart banner.
    pub fn take_restart_requested(&mut self) -> bool {
        std::mem::replace(&mut self.restart_requested, false)
    }

    pub fn take_diagnostic_requested(&mut self) -> bool {
        std::mem::take(&mut self.diagnostic_requested)
    }

    /// Drain any Debug tab actions emitted during the last frame.
    pub fn take_debug_commands(&mut self) -> Vec<DebugCommand> {
        std::mem::take(&mut self.debug_commands)
    }

    /// Target texture format egui renders into: always sRGB (`Rgba8UnormSrgb`
    /// offscreen when HDR is active so `egui-wgpu` uses its linear-framebuffer
    /// shader; the live sRGB swapchain format directly in SDR).
    fn overlay_target_format(presenter: &Presenter) -> wgpu::TextureFormat {
        if presenter.hdr_active() {
            fn64_render_wgpu::HDR_OVERLAY_TARGET_FORMAT
        } else {
            presenter.surface_texture_format()
        }
    }

    /// Create the egui GPU pipeline while the window is still being set up.
    pub fn prepare(&mut self, presenter: &Presenter) {
        self.inner
            .prepare_wgpu(presenter.device(), Self::overlay_target_format(presenter));
    }

    /// Whether anything at all needs the egui pass this frame. `present()`
    /// takes the plain blit path when this is false, so a run with all
    /// surfaces closed pays exactly what it paid before.
    pub fn active(&self, video: &VideoConfig) -> bool {
        self.inner
            .active_with_overlays(video.hud_visible(), video.input_overlay_visible())
    }

    /// A keyboard key arrived while a capture was armed. Delete/Backspace
    /// clears either kind of slot; any other key binds a keyboard slot.
    /// Returns true when the event changed the active capture.
    pub fn apply_key_capture(&mut self, config: &mut InputConfig, key: KeyCode) -> bool {
        let clear = matches!(key, KeyCode::Delete | KeyCode::Backspace);
        let Some(resolution) = self.inner.resolve_key_capture(clear) else {
            return false;
        };
        self.controls_draft_snapshot
            .get_or_insert_with(|| config.clone());
        if config.active_game_id().is_some() {
            let _ = config.enable_active_game_profile();
        }
        match resolution {
            fn64_ui::CaptureResolution::UnbindKey(target) => {
                config.unbind_key(bind_target_from_ui(target));
            }
            fn64_ui::CaptureResolution::UnbindPad(target) => {
                config.unbind_pad_for_port(
                    self.selected_control_port,
                    n64_button_from_ui(target),
                );
            }
            fn64_ui::CaptureResolution::BindKey(target) => {
                config.bind_key(bind_target_from_ui(target), key);
            }
        }
        config.save();
        if clear {
            println!("[fn64-shell] input: cleared binding via settings overlay");
        } else {
            println!("[fn64-shell] input: bound {key:?} via settings overlay");
        }
        true
    }

    /// A gamepad button arrived while a gamepad capture or One Pad "Change a
    /// button" physical-button pick was armed.
    pub fn apply_pad_capture(&mut self, config: &mut InputConfig, button: gilrs::Button) {
        if self.inner.controls_awaiting_physical_button() {
            // The pad's own Back button obeys the `Cancel` legend so gamepad
            // users can always cancel out of Phase A without being trapped.
            if self.pad_press_is_back {
                let _ = self.inner.cancel_controls_physical_pick();
                return;
            }
            if let Some(phys) = crate::gamepad::physical_button_from_gilrs(button) {
                let _ = self.inner.select_controls_physical_button(phys);
            }
            return;
        }
        let Some(target) = self.inner.resolve_pad_capture() else {
            return;
        };
        self.controls_draft_snapshot
            .get_or_insert_with(|| config.clone());
        if config.active_game_id().is_some() {
            let _ = config.enable_active_game_profile();
        }
        config.bind_pad_for_port(
            self.selected_control_port,
            n64_button_from_ui(target),
            button,
        );
        config.save();
        println!(
            "[fn64-shell] input: bound gamepad P{} {button:?} via settings overlay",
            self.selected_control_port + 1
        );
    }

    pub fn poll_gamepads(&mut self, gamepads: &mut Gamepads) {
        if !self.inner.open {
            self.controls_draft_snapshot = None;
        }
        gamepads.sticks.sync_overlay(&mut self.inner);
        gamepads.poll();
        self.pad_press_is_back = gamepads.last_press_is_back();
    }

    pub fn stick_changed(&self, raw: (f32, f32), status: fn64_ui::StickCalibration) -> bool {
        self.tab() == Tab::Input && self.drawn_stick != (raw, status)
    }

    /// Run the UI and paint it over the just-blitted framebuffer. Call from
    /// `Shell::present` INSTEAD of the plain blit path when open.
    #[allow(clippy::too_many_arguments)]
    pub fn render_over(
        &mut self,
        presenter: &mut Presenter,
        window: &winit::window::Window,
        config: &mut InputConfig,
        video: &mut VideoConfig,
        audio: &mut crate::audio_config::AudioConfig,
        audio_controls: Option<&fn64_audio::AudioPresentationControls>,
        window_focused: bool,
        gamepads: &mut Gamepads,
        hud: Option<&HudReadout>,
        input_visualizer: Option<InputVisualizerSnapshot>,
        title_settings: Option<&mut crate::title::TitleSettingsState>,
        debug: Option<DebugSnapshot<'_>>,
        frame_presenter: &mut crate::zoom_fill::FramePresenter,
    ) -> Result<PresentOutcome, PresentError> {
        // Synchronize HDR surface format & egui renderer BEFORE `run_frame`.
        let hdr_before = video.effective_hdr();
        presenter.set_hdr_mode(hdr_before.presentation());
        let overlay_format = Self::overlay_target_format(presenter);
        self.inner.prepare_wgpu(presenter.device(), overlay_format);

        let size = window.inner_size();
        let was_aspect = crate::widescreen::requested_aspect();
        let (width, height) = (size.width.max(1), size.height.max(1));
        let scale_factor = window.scale_factor() as f32;

        let active_pad_name = gamepads.active_name();
        let restart_pending = !self.simulation_locked
            && title_settings
                .as_deref()
                .is_some_and(crate::title::TitleSettingsState::restart_pending);
        let title_entries = title_settings
            .as_deref()
            .map(crate::title::TitleSettingsState::entries)
            .unwrap_or_default();
        if let Some(controls) = audio_controls {
            controls.reclaim_retired_tracks();
        }
        let active_music_track = audio_controls
            .and_then(fn64_audio::AudioPresentationControls::active_music_track);
        let audio_snapshot = fn64_ui::AudioSnapshot {
            master_volume: audio.master_volume,
            music_volume: audio.music_volume,
            sfx_volume: audio.sfx_volume,
            muted: audio.muted,
            mute_on_unfocus: audio.mute_on_unfocus,
            limiter_enabled: audio.limiter_enabled,
            custom_audio_pack_enabled: audio.custom_audio_pack_enabled,
            audio_pack_tracks_indexed: audio_controls.map_or(
                0,
                fn64_audio::AudioPresentationControls::audio_pack_tracks_indexed,
            ),
            active_music_track: active_music_track.as_deref(),
            device_recovery_count: audio_controls.map_or(
                0,
                fn64_audio::AudioPresentationControls::device_recovery_count,
            ),
        };
        let netplay_snapshot = self.netplay_lobby.snapshot();
        let inspector_owned = crate::input_presets::build_controls_inspector(
            config,
            gamepads,
            self.selected_control_port,
            self.controls_game_title.as_deref(),
            self.controls_saved_pak,
            self.controls_active_pak,
            self.controls_pak_locked_reason.as_deref(),
            self.control_status_notice.as_deref(),
        );
        let mut custom_preset_buf = Vec::new();
        let mut snapshot = build_snapshot(
            config,
            video,
            presenter.hdr_active(),
            audio_snapshot,
            netplay_snapshot,
            active_pad_name.as_deref(),
            gamepads.raw_stick(),
            hud,
            input_visualizer,
            &title_entries,
            restart_pending,
            debug,
        );
        snapshot.input.inspector = Some(inspector_owned.as_snapshot(&mut custom_preset_buf));
        snapshot.diagnostics = self.diagnostics.status();
        snapshot.video.motion_active = self.motion_active;
        snapshot.video.motion_inactive_reason = self.motion_inactive_reason.as_deref();
        if !self.inner.open {
            self.controls_draft_snapshot = None;
        }
        gamepads.sticks.sync_overlay(&mut self.inner);
        snapshot.input.calibration = gamepads.sticks.status();
        if let Some(insp) = snapshot.input.inspector.as_mut() {
            insp.calibration = snapshot.input.calibration;
        }
        self.drawn_stick = (snapshot.input.raw_stick, snapshot.input.calibration);
        let frame = self
            .inner
            .run_frame((width, height), scale_factor, &snapshot);
        drop(title_entries);
        for cmd in &frame.commands {
            gamepads.sticks.command(cmd, config);
            self.netplay_lobby.apply_ui_command(cmd);
            match cmd {
                fn64_ui::UiCommand::SelectControlPort(port) => {
                    if (1..=4).contains(port) {
                        self.selected_control_port = usize::from(*port - 1);
                        self.inner.capture = None;
                    }
                }
                fn64_ui::UiCommand::SetControlPak(choice) => {
                    self.pending_pak_choice = Some(*choice);
                }
                fn64_ui::UiCommand::RestartForControlPak => {
                    self.pending_pak_restart = true;
                }
                fn64_ui::UiCommand::SwapPhysicalPadButton { .. }
                | fn64_ui::UiCommand::SelectControlPreset(_)
                | fn64_ui::UiCommand::SetDeadzone { .. }
                | fn64_ui::UiCommand::ClearKeyBinding(_)
                | fn64_ui::UiCommand::ClearPadBinding(_) => {
                    self.controls_draft_snapshot
                        .get_or_insert_with(|| config.clone());
                }
                fn64_ui::UiCommand::KeepControlsForGameOnly
                | fn64_ui::UiCommand::KeepControlsForEveryGame
                | fn64_ui::UiCommand::UseGlobalControlsForGame
                | fn64_ui::UiCommand::SaveCustomControlPreset { .. }
                | fn64_ui::UiCommand::DeleteCustomControlPreset { .. }
                | fn64_ui::UiCommand::RestoreInputDefaults
                | fn64_ui::UiCommand::CloseOverlay => {
                    self.controls_draft_snapshot = None;
                }
                fn64_ui::UiCommand::UndoControlsDraft => {
                    if let Some(prev) = self.controls_draft_snapshot.take() {
                        config.restore_bindings_from_snapshot(&prev);
                        config.save();
                    }
                }
                fn64_ui::UiCommand::TestPortRumble { port } => {
                    let idx = usize::from((*port).clamp(1, 4) - 1);
                    let outcome = gamepads.trigger_rumble_test(idx, std::time::Instant::now());
                    self.control_status_notice = Some(outcome.message(*port));
                }
                fn64_ui::UiCommand::SetRumbleEnabled(enabled) => {
                    apply_ingame_rumble_toggle(config, *enabled);
                    gamepads.apply_rumble_config(config);
                }
                fn64_ui::UiCommand::ExportDiagnosticZip => self.diagnostic_requested = true,
                fn64_ui::UiCommand::ToggleFlightRecording => {
                    self.debug_commands.push(DebugCommand::ToggleFlightRecording);
                }
                fn64_ui::UiCommand::CaptureStateDigest => {
                    self.debug_commands.push(DebugCommand::CaptureStateDigest);
                }
                fn64_ui::UiCommand::ExportBugReportBundle => {
                    self.debug_commands.push(DebugCommand::ExportBugReportBundle);
                }
                fn64_ui::UiCommand::ToggleTextureDump => {
                    self.debug_commands.push(DebugCommand::ToggleTextureDump);
                }
                _ => {}
            }
        }
        if !self.inner.open {
            self.controls_draft_snapshot = None;
        }
        gamepads.sticks.sync_overlay(&mut self.inner);
        if apply_commands_with_lock_and_port(
            &frame.commands,
            config,
            video,
            audio,
            audio_controls,
            window_focused,
            title_settings,
            self.simulation_locked,
            self.selected_control_port,
            std::array::from_fn(|port| gamepads.uses_n64_map(port)),
        ) {
            self.restart_requested = true;
        }

        if frame.needs_immediate_repaint || video.effective_hdr() != hdr_before {
            window.request_redraw();
        }

        frame_presenter.prepare(presenter);
        let now_aspect = crate::widescreen::requested_aspect();
        if was_aspect != now_aspect
            && window.fullscreen().is_none()
            && !window.is_maximized()
        {
            let limit = window
                .current_monitor()
                .map_or(u32::MAX, |m| m.size().width);
            let (target_width, target_height) = now_aspect.window_size(height, limit);
            let _ = window.request_inner_size(winit::dpi::PhysicalSize::new(
                target_width.max(1),
                target_height.max(1),
            ));
        }
        let viewport = crate::zoom_fill::docked_viewport(
            (width, height),
            presenter.game_area((width, height), video.frame_shape()),
            frame_presenter.source_size(),
            video,
        );
        let prepared = self.inner.prepare_gpu_frame(
            presenter.device(),
            presenter.queue(),
            overlay_format,
            frame.full_output,
            (width, height),
        );
        let post_config = video.post_process_config();
        let output_encoding = presenter.output_encoding();
        let hdr_active = presenter.hdr_active();
        let outcome = presenter.render_with(|encoder, target, device, queue| {
            if hdr_active {
                let overlay_view =
                    frame_presenter.encode_hdr_scene(encoder, (width, height), viewport, post_config);
                self.inner.encode_gpu_frame_cleared(
                    device,
                    queue,
                    encoder,
                    &overlay_view,
                    &prepared,
                );
                frame_presenter.composite_hdr_overlay(encoder, target, output_encoding);
            } else {
                frame_presenter.encode_chain(
                    encoder,
                    target,
                    viewport,
                    post_config,
                    output_encoding,
                );
                self.inner
                    .encode_gpu_frame(device, queue, encoder, target, &prepared);
            }
        });
        self.inner.finish_gpu_frame(prepared);
        outcome
    }
}

/// Apply an in-game Vibration toggle strictly to the active game's per-game
/// profile (materializing it first when an active game is loaded) so toggling
/// Vibration during gameplay never mutates the global default.
pub(crate) fn apply_ingame_rumble_toggle(config: &mut InputConfig, enabled: bool) {
    if config.active_game_id().is_some() {
        let _ = config.enable_active_game_profile();
    }
    config.set_rumble_enabled(enabled);
    config.save();
}

/// Whether the player has left `code` to the shell.
pub fn shortcut_unbound(config: &InputConfig, code: KeyCode) -> bool {
    config.button_for_key(code).is_none() && config.stick_axis(code).is_none()
}

/// Dedicated Instant Replay clip shortcut (`F10`), kept strictly separate from
/// `F9` Load State so enabling Instant Replay never hijacks save-state loads.
pub fn replay_shortcut_available(config: &InputConfig, overlay_open: bool, code: KeyCode) -> bool {
    !overlay_open
        && code == KeyCode::F10
        && shortcut_unbound(config, code)
        && config.effective_screenshot_key() != Some(code)
}

pub fn frame_rate_readout(
    target: FrameRateTarget,
    compatibility: fn64_render_wgpu::FrameRateCompatibility,
) -> String {
    if target == FrameRateTarget::Native {
        "Native (F6)".to_owned()
    } else {
        format!("{} / {} (F6)", target.label(), compatibility.short_badge())
    }
}

pub fn geometry_readout(
    selected: Option<crate::video_config::ResolvedScale>,
    staged_scale: u32,
    width: u32,
    height: u32,
) -> String {
    fn64_ui::geometry_readout(selected.map(resolution_to_ui), staged_scale, width, height)
}

pub fn camera_readout(field: CameraAspect, selected: Option<CameraAspect>) -> String {
    fn64_ui::camera_readout(aspect_to_ui(field), selected.map(aspect_to_ui))
}

/// Compact display of a keyboard binding ("KeyX" -> "X", "Digit4" -> "4").
pub(crate) fn key_label(key: KeyCode) -> String {
    let name = format!("{key:?}");
    name.strip_prefix("Key")
        .or_else(|| name.strip_prefix("Digit"))
        .unwrap_or(&name)
        .to_string()
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot<'a>(
    config: &InputConfig,
    video: &'a VideoConfig,
    hdr_active: bool,
    audio: fn64_ui::AudioSnapshot<'a>,
    netplay: fn64_ui::NetplaySnapshot<'a>,
    active_pad_name: Option<&'a str>,
    raw_stick: (f32, f32),
    hud: Option<&'a HudReadout>,
    input_visualizer: Option<InputVisualizerSnapshot>,
    title_settings: &'a [fn64_ui::TitleSettingEntry<'a>],
    restart_pending: bool,
    debug: Option<DebugSnapshot<'a>>,
) -> fn64_ui::UiSnapshot<'a> {
    let effective_stick = config.effective_keyboard_stick();
    let effective_keyboard = config.effective_keyboard();
    let effective_gamepad = config.effective_gamepad_map_for_port(0);
    let key_stick_labels = std::array::from_fn(|i| {
        let dir = stick_dir_from_ui(fn64_ui::StickDir::ALL[i]);
        effective_stick.get(&dir).map(|&k| key_label(k))
    });
    let key_button_labels = std::array::from_fn(|i| {
        let btn = n64_button_from_ui(fn64_ui::N64Button::ALL[i]);
        effective_keyboard.get(&btn).map(|&k| key_label(k))
    });
    let pad_button_labels = std::array::from_fn(|i| {
        let btn = n64_button_from_ui(fn64_ui::N64Button::ALL[i]);
        effective_gamepad.get(&btn).map(|&b| format!("{b:?}"))
    });

    fn64_ui::UiSnapshot {
        diagnostics: Default::default(),
        input: fn64_ui::InputSnapshot {
            active_pad_name,
            raw_stick,
            calibration: Default::default(),
            deadzone: config.effective_deadzone(),
            key_stick_labels,
            key_button_labels,
            pad_button_labels,
            inspector: None,
        },
        video: fn64_ui::VideoSnapshot {
            hud_visible: video.hud_visible(),
            input_visualizer_visible: video.input_overlay_visible(),
            widescreen_profile_id: crate::widescreen::profile_id(),
            widescreen_enabled: crate::widescreen::enabled(),
            camera_aspect: aspect_to_ui(crate::widescreen::requested_aspect()),
            resolution_id: video.resolution_key(),
            geometry_supported: video.geometry_control.is_some(),
            game_resolution: resolution_to_ui(video.effective_scale()),
            upscale_style: upscale_style_to_ui(video.effective_upscale_style()),
            sprite_filter: sprite_filter_to_ui(video.effective_sprite_filter()),
            msaa: msaa_to_ui(video.effective_msaa()),
            anti_aliasing: anti_aliasing_to_ui(video.effective_anti_aliasing()),
            vi_deblur: video.effective_vi_deblur(),
            crt_mode: crt_mode_to_ui(video.effective_crt()),
            display_filter: display_filter_to_ui(video.display_filter),
            integer_scale: video.effective_integer_scale(),
            hdr_mode: hdr_mode_to_ui(video.effective_hdr()),
            hdr_active,
            remaster_lighting: remaster_lighting_to_ui(video.effective_remaster_lighting()),
            // Live host display pacing (Native / 30 / 60 / 120 Hz) is active on
            // the window presenter; compatibility telemetry surfaces any motion
            // limits or advisories automatically.
            interpolation_supported: true,
            frame_rate_target: frame_rate_to_ui(video.effective_frame_rate()),
            frame_rate_compatibility: frame_rate_compatibility_to_ui(
                video.frame_rate_compatibility(),
            ),
            motion_interpolation: motion_interpolation_to_ui(
                video.effective_motion_interpolation(),
            ),
            motion_active: false,
            motion_inactive_reason: None,
            overscan: video.editable_overscan(),
            zoom_fill: video.zoom_fill,
        },
        audio,
        netplay,
        hud,
        input_visualizer,
        title_settings,
        restart_pending,
        debug,
    }
}

/// Apply typed [`fn64_ui::UiCommand`]s onto shell state and persist changed configs.
/// Returns `true` if [`fn64_ui::UiCommand::RestartNow`] was requested.
pub fn apply_commands(
    commands: &[fn64_ui::UiCommand],
    config: &mut InputConfig,
    video: &mut VideoConfig,
    audio: &mut crate::audio_config::AudioConfig,
    audio_controls: Option<&fn64_audio::AudioPresentationControls>,
    window_focused: bool,
    title_settings: Option<&mut crate::title::TitleSettingsState>,
) -> bool {
    apply_commands_with_lock(
        commands,
        config,
        video,
        audio,
        audio_controls,
        window_focused,
        title_settings,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn apply_commands_with_lock(
    commands: &[fn64_ui::UiCommand],
    config: &mut InputConfig,
    video: &mut VideoConfig,
    audio: &mut crate::audio_config::AudioConfig,
    audio_controls: Option<&fn64_audio::AudioPresentationControls>,
    window_focused: bool,
    title_settings: Option<&mut crate::title::TitleSettingsState>,
    simulation_locked: bool,
) -> bool {
    apply_commands_with_lock_and_port(
        commands,
        config,
        video,
        audio,
        audio_controls,
        window_focused,
        title_settings,
        simulation_locked,
        0,
        [false; 4],
    )
}

#[allow(clippy::too_many_arguments)]
pub fn apply_commands_with_lock_and_port(
    commands: &[fn64_ui::UiCommand],
    config: &mut InputConfig,
    video: &mut VideoConfig,
    audio: &mut crate::audio_config::AudioConfig,
    audio_controls: Option<&fn64_audio::AudioPresentationControls>,
    window_focused: bool,
    mut title_settings: Option<&mut crate::title::TitleSettingsState>,
    simulation_locked: bool,
    selected_port: usize,
    n64_pads: [bool; 4],
) -> bool {
    let mut input_dirty = false;
    let mut video_dirty = false;
    let mut audio_changed = false;
    let mut audio_dirty = false;
    let mut restart_requested = false;

    for command in commands {
        match command {
            fn64_ui::UiCommand::SetDeadzone { deadzone, commit } => {
                if config.active_game_id().is_some() {
                    let _ = config.enable_active_game_profile();
                }
                config.set_deadzone(*deadzone);
                if *commit {
                    input_dirty = true;
                }
            }
            fn64_ui::UiCommand::RestoreInputDefaults => {
                config.restore_defaults();
                input_dirty = true;
            }
            fn64_ui::UiCommand::SetControlScope(scope) => {
                // Non-destructive: switching to Global never deletes a saved
                // per-game profile on disk (only explicit `UseGlobalControlsForGame`
                // removes a game's override).
                if matches!(scope, fn64_ui::ControlScope::PerGame)
                    && config.enable_active_game_profile().is_some()
                {
                    input_dirty = true;
                }
            }
            fn64_ui::UiCommand::UseGlobalControlsForGame => {
                if config.reset_active_game_profile() {
                    input_dirty = true;
                }
            }
            fn64_ui::UiCommand::KeepControlsForGameOnly => {
                if config.enable_active_game_profile().is_some() {
                    input_dirty = true;
                }
            }
            fn64_ui::UiCommand::KeepControlsForEveryGame => {
                config.promote_port_controls_to_global(selected_port);
                input_dirty = true;
            }
            fn64_ui::UiCommand::SwapPhysicalPadButton {
                port,
                physical,
                target,
            } => {
                let port_idx = usize::from((*port).clamp(1, 4) - 1);
                if let Some(gilrs_btn) = crate::gamepad::gilrs_button_from_physical(*physical) {
                    if config.active_game_id().is_some() {
                        let _ = config.enable_active_game_profile();
                    }
                    config.swap_pad_button_for_port(
                        port_idx,
                        n64_pads[port_idx],
                        gilrs_btn,
                        target.map(n64_button_from_ui),
                    );
                    input_dirty = true;
                }
            }
            fn64_ui::UiCommand::SetControllerProfile { port, profile } => {
                if config.active_game_id().is_some() {
                    let _ = config.enable_active_game_profile();
                }
                config.set_profile_override(*port, *profile);
                input_dirty = true;
            }
            fn64_ui::UiCommand::SelectControlPreset(id) => {
                if config.active_game_id().is_some() {
                    let _ = config.enable_active_game_profile();
                }
                if crate::input_presets::apply_preset_by_id(config, selected_port, id) {
                    input_dirty = true;
                }
            }
            fn64_ui::UiCommand::SaveCustomControlPreset { name } => {
                let _ = config.save_custom_preset(name, selected_port);
                input_dirty = true;
            }
            fn64_ui::UiCommand::DuplicateControlPreset {
                source_id,
                new_name,
            } => {
                if let Some(created) = config.duplicate_preset(source_id, new_name, selected_port) {
                    if config.active_game_id().is_some() {
                        let _ = config.enable_active_game_profile();
                    }
                    let _ = crate::input_presets::apply_preset_by_id(
                        config,
                        selected_port,
                        &created.id,
                    );
                    input_dirty = true;
                }
            }
            fn64_ui::UiCommand::RenameCustomControlPreset { id, new_name } => {
                if config.rename_custom_preset(id, new_name) {
                    input_dirty = true;
                }
            }
            fn64_ui::UiCommand::DeleteCustomControlPreset { id } => {
                if config.delete_custom_preset(id) {
                    input_dirty = true;
                }
            }
            fn64_ui::UiCommand::ClearKeyBinding(target) => {
                if config.active_game_id().is_some() {
                    let _ = config.enable_active_game_profile();
                }
                config.unbind_key(bind_target_from_ui(*target));
                input_dirty = true;
            }
            fn64_ui::UiCommand::ClearPadBinding(button) => {
                if config.active_game_id().is_some() {
                    let _ = config.enable_active_game_profile();
                }
                config.unbind_pad_for_port(selected_port, n64_button_from_ui(*button));
                input_dirty = true;
            }
            fn64_ui::UiCommand::SetRumbleEnabled(enabled) => {
                if config.active_game_id().is_some() {
                    let _ = config.enable_active_game_profile();
                }
                config.set_rumble_enabled(*enabled);
                input_dirty = true;
            }
            fn64_ui::UiCommand::SelectControlPort(_)
            | fn64_ui::UiCommand::SetControlPak(_)
            | fn64_ui::UiCommand::RestartForControlPak
            | fn64_ui::UiCommand::UndoControlsDraft
            | fn64_ui::UiCommand::TestPortRumble { .. } => {
                // Handled directly by `Overlay::render_over` / host runtime.
            }
            fn64_ui::UiCommand::SetHudVisible(visible) => {
                video.set_hud(*visible);
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetInputVisualizerVisible(visible) => {
                video.set_input_overlay(*visible);
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetGameCamera { profile_id, aspect } => {
                if simulation_locked {
                    eprintln!(
                        "[fn64-netplay] ignoring mid-session game camera change while netplay is active"
                    );
                    continue;
                }
                let aspect = aspect_from_ui(*aspect);
                video.game_cameras.insert(profile_id.clone(), aspect);
                if let Some(ts) = title_settings.as_deref_mut() {
                    ts.set_and_apply(
                        "camera",
                        fn64_ui::SettingValue::Enum(aspect.setting_variant().to_owned()),
                        video,
                        false,
                    );
                } else {
                    crate::widescreen::request(aspect);
                }
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetGameResolution {
                profile_id,
                resolution,
            } => {
                video.set_game_resolution(profile_id, resolution_from_ui(*resolution));
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetUpscaleStyle(style) => {
                video.set_upscale_style(upscale_style_from_ui(*style));
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetSpriteFilter(filter) => {
                video.set_sprite_filter(sprite_filter_from_ui(*filter));
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetMsaa(msaa) => {
                video.set_msaa(msaa_from_ui(*msaa));
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetAntiAliasing(mode) => {
                video.set_anti_aliasing(anti_aliasing_from_ui(*mode));
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetViDeblur(enabled) => {
                video.set_vi_deblur(*enabled);
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetCrtMode(crt) => {
                video.set_crt(crt_mode_from_ui(*crt));
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetDisplayFilter(filter) => {
                video.display_filter = display_filter_from_ui(*filter);
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetIntegerScale(enabled) => {
                video.set_integer_scale(*enabled);
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetHdrMode(hdr) => {
                video.set_hdr(hdr_mode_from_ui(*hdr));
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetRemasterLighting(mode) => {
                video.set_remaster_lighting(remaster_lighting_from_ui(*mode));
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetFrameRateTarget(target) => {
                video.set_frame_rate(frame_rate_from_ui(*target));
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetMotionInterpolation(mode) => {
                video.set_motion_interpolation(motion_interpolation_from_ui(*mode));
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetOverscan(overscan) => {
                video.set_overscan(*overscan);
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetZoomFill(zoom_fill) => {
                video.zoom_fill = *zoom_fill;
                video_dirty = true;
            }
            fn64_ui::UiCommand::SetMasterVolume { volume, commit } => {
                if volume.is_finite() {
                    audio.master_volume = volume.clamp(0.0, 1.0);
                    audio_changed = true;
                }
                if *commit {
                    audio_dirty = true;
                }
            }
            fn64_ui::UiCommand::SetMusicVolume { volume, commit } => {
                if volume.is_finite() {
                    audio.music_volume = volume.clamp(0.0, 1.0);
                    audio_changed = true;
                }
                if *commit {
                    audio_dirty = true;
                }
            }
            fn64_ui::UiCommand::SetSfxVolume { volume, commit } => {
                if volume.is_finite() {
                    audio.sfx_volume = volume.clamp(0.0, 1.0);
                    audio_changed = true;
                }
                if *commit {
                    audio_dirty = true;
                }
            }
            fn64_ui::UiCommand::SetMuted(muted) => {
                audio.muted = *muted;
                audio_changed = true;
                audio_dirty = true;
            }
            fn64_ui::UiCommand::SetMuteOnUnfocus(enabled) => {
                audio.mute_on_unfocus = *enabled;
                audio_changed = true;
                audio_dirty = true;
            }
            fn64_ui::UiCommand::SetAudioLimiter(enabled) => {
                audio.limiter_enabled = *enabled;
                audio_changed = true;
                audio_dirty = true;
            }
            fn64_ui::UiCommand::SetCustomAudioPackEnabled(enabled) => {
                audio.custom_audio_pack_enabled = *enabled;
                audio_changed = true;
                audio_dirty = true;
            }
            fn64_ui::UiCommand::SetTitleSetting { key, value } => {
                let ts = title_settings.as_deref_mut().unwrap_or_else(|| {
                    panic!(
                        "fn64: UiCommand::SetTitleSetting({key:?}) emitted with no active TitlePlugin"
                    )
                });
                if simulation_locked && ts.is_simulation_scoped(key) {
                    eprintln!(
                        "[fn64-netplay] ignoring mid-session simulation setting `{key}` while netplay is active"
                    );
                    continue;
                }
                ts.set_and_apply(key, value.clone(), video, true);
                if key == "camera" {
                    video_dirty = true;
                }
            }
            fn64_ui::UiCommand::RestartNow => {
                if simulation_locked {
                    eprintln!(
                        "[fn64-netplay] ignoring mid-session restart request while netplay is active"
                    );
                    continue;
                }
                restart_requested = true;
            }
            fn64_ui::UiCommand::CalibrateStick
            | fn64_ui::UiCommand::CancelStick
            | fn64_ui::UiCommand::SaveStick
            | fn64_ui::UiCommand::ToggleFlightRecording
            | fn64_ui::UiCommand::CaptureStateDigest
            | fn64_ui::UiCommand::ExportDiagnosticZip
            | fn64_ui::UiCommand::ExportBugReportBundle
            | fn64_ui::UiCommand::ToggleTextureDump
            | fn64_ui::UiCommand::NetplaySetMode(_)
            | fn64_ui::UiCommand::NetplaySetRoomCode(_)
            | fn64_ui::UiCommand::NetplaySetDirectAddr(_)
            | fn64_ui::UiCommand::NetplaySetRelayUrl(_)
            | fn64_ui::UiCommand::NetplaySetDelayPolls(_)
            | fn64_ui::UiCommand::NetplaySetSpectatorReplay(_)
            | fn64_ui::UiCommand::NetplayHost
            | fn64_ui::UiCommand::NetplayJoin
            | fn64_ui::UiCommand::NetplayDisconnect
            | fn64_ui::UiCommand::NetplaySwapPortOwnership
            | fn64_ui::UiCommand::NetplayExportDesyncReplay => {
                // Handled by `Overlay`'s NetplayLobbyState / DebugCommand drain.
            }
            fn64_ui::UiCommand::CloseOverlay => {
                // `fn64_ui::Overlay::run_frame` already updated `self.open = false`.
            }
        }
    }

    if audio_changed {
        if let Some(controls) = audio_controls {
            audio.apply_to(controls, window_focused);
        }
    }
    if input_dirty {
        config.save();
    }
    if video_dirty {
        video.save();
    }
    if audio_dirty {
        audio.save();
    }
    restart_requested
}

fn n64_button_from_ui(button: fn64_ui::N64Button) -> N64Button {
    match button {
        fn64_ui::N64Button::A => N64Button::A,
        fn64_ui::N64Button::B => N64Button::B,
        fn64_ui::N64Button::Start => N64Button::Start,
        fn64_ui::N64Button::Z => N64Button::Z,
        fn64_ui::N64Button::L => N64Button::L,
        fn64_ui::N64Button::R => N64Button::R,
        fn64_ui::N64Button::CUp => N64Button::CUp,
        fn64_ui::N64Button::CDown => N64Button::CDown,
        fn64_ui::N64Button::CLeft => N64Button::CLeft,
        fn64_ui::N64Button::CRight => N64Button::CRight,
        fn64_ui::N64Button::DUp => N64Button::DUp,
        fn64_ui::N64Button::DDown => N64Button::DDown,
        fn64_ui::N64Button::DLeft => N64Button::DLeft,
        fn64_ui::N64Button::DRight => N64Button::DRight,
    }
}

fn stick_dir_from_ui(dir: fn64_ui::StickDir) -> StickDir {
    match dir {
        fn64_ui::StickDir::Up => StickDir::Up,
        fn64_ui::StickDir::Down => StickDir::Down,
        fn64_ui::StickDir::Left => StickDir::Left,
        fn64_ui::StickDir::Right => StickDir::Right,
    }
}

fn bind_target_from_ui(target: fn64_ui::BindTarget) -> BindTarget {
    match target {
        fn64_ui::BindTarget::Button(button) => BindTarget::Button(n64_button_from_ui(button)),
        fn64_ui::BindTarget::Stick(dir) => BindTarget::Stick(stick_dir_from_ui(dir)),
    }
}

fn aspect_to_ui(aspect: CameraAspect) -> fn64_ui::CameraAspect {
    match aspect {
        CameraAspect::Original => fn64_ui::CameraAspect::Original,
        CameraAspect::Widescreen => fn64_ui::CameraAspect::Widescreen,
        CameraAspect::Ultrawide => fn64_ui::CameraAspect::Ultrawide,
    }
}

fn aspect_from_ui(aspect: fn64_ui::CameraAspect) -> CameraAspect {
    match aspect {
        fn64_ui::CameraAspect::Original => CameraAspect::Original,
        fn64_ui::CameraAspect::Widescreen => CameraAspect::Widescreen,
        fn64_ui::CameraAspect::Ultrawide => CameraAspect::Ultrawide,
    }
}

fn display_filter_to_ui(filter: DisplayFilter) -> fn64_ui::DisplayFilter {
    match filter {
        DisplayFilter::Sharp => fn64_ui::DisplayFilter::Sharp,
        DisplayFilter::Smooth => fn64_ui::DisplayFilter::Smooth,
    }
}

fn display_filter_from_ui(filter: fn64_ui::DisplayFilter) -> DisplayFilter {
    match filter {
        fn64_ui::DisplayFilter::Sharp => DisplayFilter::Sharp,
        fn64_ui::DisplayFilter::Smooth => DisplayFilter::Smooth,
    }
}

fn resolution_to_ui(scale: crate::video_config::ResolvedScale) -> fn64_ui::RenderResolution {
    match scale {
        crate::video_config::ResolvedScale::X1 => fn64_ui::RenderResolution::Native,
        crate::video_config::ResolvedScale::X2 => fn64_ui::RenderResolution::Double,
        crate::video_config::ResolvedScale::X4 => fn64_ui::RenderResolution::Quadruple,
    }
}

fn resolution_from_ui(resolution: fn64_ui::RenderResolution) -> RenderResolution {
    match resolution {
        fn64_ui::RenderResolution::Native => RenderResolution::Native,
        fn64_ui::RenderResolution::Double => RenderResolution::Double,
        fn64_ui::RenderResolution::Quadruple => RenderResolution::Quadruple,
    }
}

fn upscale_style_to_ui(style: UpscaleStyle) -> fn64_ui::UpscaleStyle {
    match style {
        UpscaleStyle::CrispHd => fn64_ui::UpscaleStyle::CrispHd,
        UpscaleStyle::NativeMatch => fn64_ui::UpscaleStyle::NativeMatch,
    }
}

fn upscale_style_from_ui(style: fn64_ui::UpscaleStyle) -> UpscaleStyle {
    match style {
        fn64_ui::UpscaleStyle::CrispHd => UpscaleStyle::CrispHd,
        fn64_ui::UpscaleStyle::NativeMatch => UpscaleStyle::NativeMatch,
    }
}

fn sprite_filter_to_ui(filter: SpriteFilter) -> fn64_ui::SpriteFilter {
    match filter {
        SpriteFilter::Off => fn64_ui::SpriteFilter::Off,
        SpriteFilter::Smooth => fn64_ui::SpriteFilter::Smooth,
        SpriteFilter::EdgeSmooth => fn64_ui::SpriteFilter::EdgeSmooth,
        SpriteFilter::Smart2d => fn64_ui::SpriteFilter::Smart2d,
    }
}

fn sprite_filter_from_ui(filter: fn64_ui::SpriteFilter) -> SpriteFilter {
    match filter {
        fn64_ui::SpriteFilter::Off => SpriteFilter::Off,
        fn64_ui::SpriteFilter::Smooth => SpriteFilter::Smooth,
        fn64_ui::SpriteFilter::EdgeSmooth => SpriteFilter::EdgeSmooth,
        fn64_ui::SpriteFilter::Smart2d => SpriteFilter::Smart2d,
    }
}

fn anti_aliasing_to_ui(mode: AntiAliasing) -> fn64_ui::AntiAliasing {
    match mode {
        AntiAliasing::Off => fn64_ui::AntiAliasing::Off,
        AntiAliasing::Fxaa => fn64_ui::AntiAliasing::Fxaa,
    }
}

fn anti_aliasing_from_ui(mode: fn64_ui::AntiAliasing) -> AntiAliasing {
    match mode {
        fn64_ui::AntiAliasing::Off => AntiAliasing::Off,
        fn64_ui::AntiAliasing::Fxaa => AntiAliasing::Fxaa,
    }
}

fn msaa_to_ui(mode: MsaaMode) -> fn64_ui::MsaaMode {
    match mode {
        MsaaMode::Off => fn64_ui::MsaaMode::Off,
        MsaaMode::X4 => fn64_ui::MsaaMode::X4,
    }
}

fn msaa_from_ui(mode: fn64_ui::MsaaMode) -> MsaaMode {
    match mode {
        fn64_ui::MsaaMode::Off => MsaaMode::Off,
        fn64_ui::MsaaMode::X4 => MsaaMode::X4,
    }
}

fn crt_mode_to_ui(mode: CrtMode) -> fn64_ui::CrtMode {
    match mode {
        CrtMode::Off => fn64_ui::CrtMode::Off,
        CrtMode::Scanlines => fn64_ui::CrtMode::Scanlines,
        CrtMode::ApertureGrille => fn64_ui::CrtMode::ApertureGrille,
        CrtMode::StudioMonitor => fn64_ui::CrtMode::StudioMonitor,
    }
}

fn crt_mode_from_ui(mode: fn64_ui::CrtMode) -> CrtMode {
    match mode {
        fn64_ui::CrtMode::Off => CrtMode::Off,
        fn64_ui::CrtMode::Scanlines => CrtMode::Scanlines,
        fn64_ui::CrtMode::ApertureGrille => CrtMode::ApertureGrille,
        fn64_ui::CrtMode::StudioMonitor => CrtMode::StudioMonitor,
    }
}

fn hdr_mode_to_ui(mode: HdrMode) -> fn64_ui::HdrMode {
    match mode {
        HdrMode::Off => fn64_ui::HdrMode::Off,
        HdrMode::Auto => fn64_ui::HdrMode::Auto,
    }
}

fn hdr_mode_from_ui(mode: fn64_ui::HdrMode) -> HdrMode {
    match mode {
        fn64_ui::HdrMode::Off => HdrMode::Off,
        fn64_ui::HdrMode::Auto => HdrMode::Auto,
    }
}

fn remaster_lighting_to_ui(mode: RemasterLightingMode) -> fn64_ui::RemasterLightingMode {
    match mode {
        RemasterLightingMode::Off => fn64_ui::RemasterLightingMode::Off,
        RemasterLightingMode::Subtle => fn64_ui::RemasterLightingMode::Subtle,
    }
}

fn remaster_lighting_from_ui(mode: fn64_ui::RemasterLightingMode) -> RemasterLightingMode {
    match mode {
        fn64_ui::RemasterLightingMode::Off => RemasterLightingMode::Off,
        fn64_ui::RemasterLightingMode::Subtle => RemasterLightingMode::Subtle,
    }
}

pub(crate) fn frame_rate_to_ui(target: FrameRateTarget) -> fn64_ui::FrameRateTarget {
    match target {
        FrameRateTarget::Native => fn64_ui::FrameRateTarget::Native,
        FrameRateTarget::Hz30 => fn64_ui::FrameRateTarget::Hz30,
        FrameRateTarget::Hz60 => fn64_ui::FrameRateTarget::Hz60,
        FrameRateTarget::Hz120 => fn64_ui::FrameRateTarget::Hz120,
    }
}

fn frame_rate_from_ui(target: fn64_ui::FrameRateTarget) -> FrameRateTarget {
    match target {
        fn64_ui::FrameRateTarget::Native => FrameRateTarget::Native,
        fn64_ui::FrameRateTarget::Hz30 => FrameRateTarget::Hz30,
        fn64_ui::FrameRateTarget::Hz60 => FrameRateTarget::Hz60,
        fn64_ui::FrameRateTarget::Hz120 => FrameRateTarget::Hz120,
    }
}

fn motion_interpolation_to_ui(mode: MotionInterpolation) -> fn64_ui::MotionInterpolation {
    match mode {
        MotionInterpolation::Off => fn64_ui::MotionInterpolation::Off,
        MotionInterpolation::Guarded3d => fn64_ui::MotionInterpolation::Guarded3d,
    }
}

fn motion_interpolation_from_ui(mode: fn64_ui::MotionInterpolation) -> MotionInterpolation {
    match mode {
        fn64_ui::MotionInterpolation::Off => MotionInterpolation::Off,
        fn64_ui::MotionInterpolation::Guarded3d => MotionInterpolation::Guarded3d,
    }
}

fn render_frame_rate_to_ui(
    target: fn64_render_wgpu::FrameRateTarget,
) -> fn64_ui::FrameRateTarget {
    match target {
        fn64_render_wgpu::FrameRateTarget::Native => fn64_ui::FrameRateTarget::Native,
        fn64_render_wgpu::FrameRateTarget::Hz30 => fn64_ui::FrameRateTarget::Hz30,
        fn64_render_wgpu::FrameRateTarget::Hz60 => fn64_ui::FrameRateTarget::Hz60,
        fn64_render_wgpu::FrameRateTarget::Hz120 => fn64_ui::FrameRateTarget::Hz120,
    }
}

fn frame_rate_compatibility_to_ui(
    compat: fn64_render_wgpu::FrameRateCompatibility,
) -> fn64_ui::FrameRateCompatibility {
    use fn64_render_wgpu::{
        FrameRateCompatibility as RenderCompat, FrameRateCompatibilityWarning as RenderWarn,
        NativeMotionLimitReason as RenderLimit,
    };
    match compat {
        RenderCompat::Supported {
            observed_logic,
            active_3d_matrices,
        } => fn64_ui::FrameRateCompatibility::Supported {
            observed_logic_hz: std::num::NonZeroU16::new(observed_logic.hz())
                .expect("ObservedLogicCadence is guaranteed nonzero"),
            active_3d_matrices,
        },
        RenderCompat::LimitedToNativeMotion(reason) => {
            let ui_reason = match reason {
                RenderLimit::NativeTargetSelected => {
                    fn64_ui::NativeMotionLimitReason::NativeTargetSelected
                }
                RenderLimit::LleOrCustomMicrocode => {
                    fn64_ui::NativeMotionLimitReason::LleOrCustomMicrocode
                }
                RenderLimit::Pure2dNo3dMatrices => {
                    fn64_ui::NativeMotionLimitReason::Pure2dNo3dMatrices
                }
                RenderLimit::AwaitingHle3dObservation => {
                    fn64_ui::NativeMotionLimitReason::AwaitingHle3dObservation
                }
                RenderLimit::TargetMatchesObservedCadence { target, observed } => {
                    fn64_ui::NativeMotionLimitReason::TargetMatchesObservedCadence {
                        target: render_frame_rate_to_ui(target),
                        observed_hz: std::num::NonZeroU16::new(observed.hz())
                            .expect("ObservedLogicCadence is guaranteed nonzero"),
                    }
                }
                RenderLimit::Hle3dReadyInterpolationInactive {
                    observed,
                    active_3d_matrices,
                } => fn64_ui::NativeMotionLimitReason::Hle3dReadyInterpolationInactive {
                    observed_hz: std::num::NonZeroU16::new(observed.hz())
                        .expect("ObservedLogicCadence is guaranteed nonzero"),
                    active_3d_matrices,
                },
            };
            fn64_ui::FrameRateCompatibility::LimitedToNativeMotion(ui_reason)
        }
        RenderCompat::Warning(warning) => {
            let ui_warning = match warning {
                RenderWarn::TargetBelowObservedCadence { target, observed } => {
                    fn64_ui::FrameRateCompatibilityWarning::TargetBelowObservedCadence {
                        target: render_frame_rate_to_ui(target),
                        observed_hz: std::num::NonZeroU16::new(observed.hz())
                            .expect("ObservedLogicCadence is guaranteed nonzero"),
                    }
                }
                RenderWarn::CpuSkinnedVertexChurn { churn } => {
                    fn64_ui::FrameRateCompatibilityWarning::CpuSkinnedVertexChurn {
                        churn: fn64_ui::model::VertexChurnPercent::try_new(churn.get())
                            .expect("VertexChurnPercent is guaranteed 0..=100"),
                    }
                }
                RenderWarn::FramebufferFeedbackDetected => {
                    fn64_ui::FrameRateCompatibilityWarning::FramebufferFeedbackDetected
                }
                RenderWarn::UnstableTransformCorrespondence => {
                    fn64_ui::FrameRateCompatibilityWarning::UnstableTransformCorrespondence
                }
            };
            fn64_ui::FrameRateCompatibility::Warning(ui_warning)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_config() -> InputConfig {
        InputConfig {
            persist: false,
            ..InputConfig::default()
        }
    }

    #[test]
    fn armed_keyboard_capture_rebinds_once_and_disarms() {
        let mut overlay = Overlay::new();
        let mut config = scratch_config();
        overlay.capture = Some(Capture::Key(fn64_ui::BindTarget::Button(
            fn64_ui::N64Button::A,
        )));

        assert!(overlay.apply_key_capture(&mut config, KeyCode::F12));
        assert_eq!(config.keyboard.get(&N64Button::A), Some(&KeyCode::F12));
        assert_eq!(overlay.capture, None);
        assert!(!overlay.apply_key_capture(&mut config, KeyCode::F11));
        assert_eq!(config.keyboard.get(&N64Button::A), Some(&KeyCode::F12));
    }

    #[test]
    fn the_pads_own_back_button_cancels_change_a_button() {
        use crate::gamepad::n64_pads::N64PadModel;
        use fn64_ui::controls::OnePadScreen;
        use fn64_ui::PhysicalButton as P;
        use gilrs::Button;

        let n64 = Some(N64PadModel::SwitchOnline);
        for (model, button, picked) in [
            (n64, Button::West, None),
            (n64, Button::East, Some(P::East)),
            (None, Button::East, None),
            (None, Button::West, Some(P::West)),
        ] {
            let mut overlay = Overlay::new();
            let mut config = scratch_config();
            overlay.open = true;
            overlay.select_tab(fn64_ui::Tab::Input);
            overlay.controls_state_mut().screen = OnePadScreen::ChangeButton;
            let mut gamepads = Gamepads::without_hardware();
            gamepads.press(model, button);
            assert!(overlay.controls_awaiting_raw_pad_input());

            overlay.poll_gamepads(&mut gamepads);
            overlay.apply_pad_capture(&mut config, gamepads.take_pressed().unwrap());
            assert!(!overlay.controls_awaiting_raw_pad_input());
            let state = overlay.controls_state_mut();
            assert_eq!(state.selected_physical, picked, "{model:?} {button:?}");
            let screen = match picked {
                None => OnePadScreen::Main,
                Some(_) => OnePadScreen::ChangeButton,
            };
            assert_eq!(state.screen, screen, "{model:?} {button:?}");
            assert_eq!(config.gamepad, InputConfig::default().gamepad);
        }
    }

    #[test]
    fn a_swap_command_uses_the_layout_of_the_pad_on_that_port() {
        let swap = |n64_pads| {
            let mut config = scratch_config();
            apply_commands_with_lock_and_port(
                &[fn64_ui::UiCommand::SwapPhysicalPadButton {
                    port: 1,
                    physical: fn64_ui::PhysicalButton::North,
                    target: Some(fn64_ui::N64Button::A),
                }],
                &mut config,
                &mut VideoConfig {
                    persist: false,
                    ..VideoConfig::default()
                },
                &mut scratch_audio(),
                None,
                true,
                None,
                false,
                0,
                n64_pads,
            );
            config.gamepad
        };
        // North is C-Up on an N64 pad, so A takes it over. A modern pad has
        // nothing on North to hand back.
        for (n64_pads, c_up) in [
            ([true, false, false, false], Some(gilrs::Button::South)),
            ([false, true, true, true], None),
        ] {
            let map = swap(n64_pads);
            assert_eq!(map.get(&N64Button::A), Some(&gilrs::Button::North));
            assert_eq!(map.get(&N64Button::CUp).copied(), c_up);
        }
    }

    #[test]
    fn delete_clears_keyboard_or_gamepad_capture_and_disarms() {
        let mut overlay = Overlay::new();
        let mut config = scratch_config();

        overlay.capture = Some(Capture::Key(fn64_ui::BindTarget::Stick(
            fn64_ui::StickDir::Up,
        )));
        assert!(overlay.apply_key_capture(&mut config, KeyCode::Delete));
        assert!(!config.keyboard_stick.contains_key(&StickDir::Up));
        assert_eq!(overlay.capture, None);

        overlay.capture = Some(Capture::Pad(fn64_ui::N64Button::Start));
        assert!(overlay.apply_key_capture(&mut config, KeyCode::Backspace));
        assert!(!config.gamepad.contains_key(&N64Button::Start));
        assert_eq!(overlay.capture, None);
    }

    fn scratch_audio() -> crate::audio_config::AudioConfig {
        crate::audio_config::AudioConfig {
            persist: false,
            ..crate::audio_config::AudioConfig::default()
        }
    }

    #[test]
    fn apply_commands_preserves_session_overscan_override_until_edited() {
        let mut config = scratch_config();
        let mut audio = scratch_audio();
        let mut video = VideoConfig {
            overscan: 0,
            saved_overscan: Some(4),
            persist: false,
            ..VideoConfig::default()
        };

        apply_commands(
            &[fn64_ui::UiCommand::SetDisplayFilter(
                fn64_ui::DisplayFilter::Smooth,
            )],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            None,
        );
        assert_eq!(video.display_filter, DisplayFilter::Smooth);
        assert_eq!(video.overscan, 0);
        assert_eq!(video.saved_overscan, Some(4));

        apply_commands(
            &[fn64_ui::UiCommand::SetOverscan(2)],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            None,
        );
        assert_eq!(video.overscan, 2);
        assert_eq!(video.saved_overscan, None);
    }

    #[test]
    fn apply_commands_updates_camera_resolution_and_input_defaults() {
        let mut config = scratch_config();
        let mut audio = scratch_audio();
        config.bind_key(BindTarget::Button(N64Button::A), KeyCode::F12);
        let mut video = VideoConfig {
            persist: false,
            ..VideoConfig::default()
        };

        apply_commands(
            &[
                fn64_ui::UiCommand::SetGameResolution {
                    profile_id: "test-game".into(),
                    resolution: fn64_ui::RenderResolution::Double,
                },
                fn64_ui::UiCommand::SetGameCamera {
                    profile_id: "test-game".into(),
                    aspect: fn64_ui::CameraAspect::Widescreen,
                },
                fn64_ui::UiCommand::RestoreInputDefaults,
            ],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            None,
        );
        assert_eq!(
            video.game_resolutions.get("test-game"),
            Some(&RenderResolution::Double)
        );
        assert_eq!(
            video.game_cameras.get("test-game"),
            Some(&CameraAspect::Widescreen)
        );
        assert_eq!(config.keyboard.get(&N64Button::A), Some(&KeyCode::KeyX));
        assert!(!config.persist);
        crate::widescreen::request(CameraAspect::Original);
    }

    #[test]
    fn quick_drawer_game_audio_reaches_the_live_mixer_and_preferences() {
        use fn64_ui::couch::GameAudioChange;
        let mut config = scratch_config();
        let mut video = VideoConfig {
            persist: false,
            ..VideoConfig::default()
        };
        let mut audio = scratch_audio();
        let controls = fn64_audio::AudioPresentationControls::new();
        for change in [
            GameAudioChange::Volume {
                percent: 37,
                commit: false,
            },
            GameAudioChange::Volume {
                percent: 37,
                commit: true,
            },
            GameAudioChange::Mute(true),
            GameAudioChange::Mute(false),
        ] {
            apply_commands_with_lock(
                &[change.into()],
                &mut config,
                &mut video,
                &mut audio,
                Some(&controls),
                true,
                None,
                true,
            );
            assert!((controls.volume() - 0.37).abs() < 1e-6);
            assert_eq!(audio.master_volume, controls.volume());
            assert_eq!(audio.muted, matches!(change, GameAudioChange::Mute(true)));
            assert_eq!(controls.muted(), audio.muted);
        }
    }

    #[test]
    fn apply_commands_updates_audio_presentation_controls_and_config() {
        let mut config = scratch_config();
        let mut video = VideoConfig {
            persist: false,
            ..VideoConfig::default()
        };
        let mut audio = scratch_audio();
        let controls = fn64_audio::AudioPresentationControls::new();

        apply_commands(
            &[
                fn64_ui::UiCommand::SetMasterVolume {
                    volume: 0.4,
                    commit: true,
                },
                fn64_ui::UiCommand::SetMusicVolume {
                    volume: 0.65,
                    commit: true,
                },
                fn64_ui::UiCommand::SetSfxVolume {
                    volume: 0.75,
                    commit: true,
                },
                fn64_ui::UiCommand::SetCustomAudioPackEnabled(false),
                fn64_ui::UiCommand::SetMuteOnUnfocus(true),
                fn64_ui::UiCommand::SetAudioLimiter(false),
            ],
            &mut config,
            &mut video,
            &mut audio,
            Some(&controls),
            false,
            None,
        );
        assert!((controls.volume() - 0.4).abs() < 1e-6);
        assert!((controls.music_volume() - 0.65).abs() < 1e-6);
        assert!((controls.sfx_volume() - 0.75).abs() < 1e-6);
        assert!(!controls.custom_audio_pack_enabled());
        assert!(controls.unfocused_muted());
        assert!(!controls.limiter_enabled());

        apply_commands(
            &[fn64_ui::UiCommand::SetMuted(true)],
            &mut config,
            &mut video,
            &mut audio,
            Some(&controls),
            true,
            None,
        );
        assert!(controls.muted());
        assert!(!controls.unfocused_muted());
    }

    #[test]
    fn apply_commands_dispatches_title_settings_and_updates_simulation_digest() {
        const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        static INPUTS: [fn64_boot_harness::AcceptedRomInput; 1] =
            [fn64_boot_harness::AcceptedRomInput {
                normalized_sha256: SHA,
                transform: fn64_boot_harness::RomTransform::Identity,
            }];
        static MANIFEST: fn64_boot_harness::TitleManifest = fn64_boot_harness::TitleManifest {
            title: "Overlay Title Test",
            normalized_rom_sha256: SHA,
            boot_context_sha256: None,
            video_profile_id: Some(SHA),
            save_chip: fn64_boot_harness::CartridgeSaveChip::SramBanked,
            cart_handle_vram: None,
            resident_sections: None,
            tv_standard: fn64_boot_harness::TvType::Ntsc,
            port_count: 4,
            accepted_inputs: &INPUTS,
        };
        let mut config = scratch_config();
        let mut audio = scratch_audio();
        let mut video = VideoConfig {
            persist: false,
            ..VideoConfig::default()
        };
        let plugin = Box::new(crate::title::LinkedTitlePlugin::new(&MANIFEST));
        let mut title_settings =
            crate::title::TitleSettingsState::new(plugin, None, SHA.to_owned());
        let before = title_settings.simulation_digest();

        apply_commands(
            &[fn64_ui::UiCommand::SetTitleSetting {
                key: "camera".into(),
                value: fn64_ui::SettingValue::Enum("widescreen".into()),
            }],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            Some(&mut title_settings),
        );
        assert_ne!(title_settings.simulation_digest(), before);
        assert_eq!(
            video.game_cameras.get(SHA),
            Some(&CameraAspect::Widescreen)
        );
        crate::widescreen::request(CameraAspect::Original);
    }

    #[test]
    fn simulation_locked_blocks_simulation_settings_camera_and_restart() {
        const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        static INPUTS: [fn64_boot_harness::AcceptedRomInput; 1] =
            [fn64_boot_harness::AcceptedRomInput {
                normalized_sha256: SHA,
                transform: fn64_boot_harness::RomTransform::Identity,
            }];
        static MANIFEST: fn64_boot_harness::TitleManifest = fn64_boot_harness::TitleManifest {
            title: "Netplay Lock Test",
            normalized_rom_sha256: SHA,
            boot_context_sha256: None,
            video_profile_id: Some(SHA),
            save_chip: fn64_boot_harness::CartridgeSaveChip::SramBanked,
            cart_handle_vram: None,
            resident_sections: None,
            tv_standard: fn64_boot_harness::TvType::Ntsc,
            port_count: 4,
            accepted_inputs: &INPUTS,
        };
        let mut config = scratch_config();
        let mut audio = scratch_audio();
        let mut video = VideoConfig {
            persist: false,
            ..VideoConfig::default()
        };
        let plugin = Box::new(crate::title::LinkedTitlePlugin::new(&MANIFEST));
        let mut title_settings =
            crate::title::TitleSettingsState::new(plugin, None, SHA.to_owned());
        let before = title_settings.simulation_digest();
        crate::widescreen::request(CameraAspect::Original);

        let restart = apply_commands_with_lock(
            &[
                fn64_ui::UiCommand::SetGameCamera {
                    profile_id: SHA.into(),
                    aspect: fn64_ui::CameraAspect::Widescreen,
                },
                fn64_ui::UiCommand::SetTitleSetting {
                    key: "camera".into(),
                    value: fn64_ui::SettingValue::Enum("widescreen".into()),
                },
                fn64_ui::UiCommand::RestartNow,
                fn64_ui::UiCommand::SetHudVisible(true),
            ],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            Some(&mut title_settings),
            true,
        );
        assert!(!restart);
        assert_eq!(title_settings.simulation_digest(), before);
        assert!(!crate::widescreen::enabled());
        assert!(video.hud_visible());
    }

    #[test]
    fn input_scope_repaints_for_motion_and_readiness_without_buttons() {
        use fn64_ui::StickCalibration::{Idle, Measuring};
        let mut overlay = Overlay::new();
        overlay.open = true;
        overlay.before_game = true;
        let rest = (0., 0.);
        let pending = Measuring { ready: false };
        overlay.drawn_stick = (rest, pending);
        assert!(!overlay.stick_changed(rest, pending));
        assert!(overlay.stick_changed((0.4, 0.), pending));
        assert!(overlay.stick_changed(rest, Measuring { ready: true }));
        let idle = |centered| Idle {
            centered,
            suggest: false,
            saved: false,
            failed: false,
        };
        overlay.drawn_stick = (rest, idle(false));
        assert!(overlay.stick_changed(rest, idle(true)));
        overlay.select_tab(Tab::Video);
        assert!(!overlay.stick_changed((0.4, 0.), pending));
    }

    #[test]
    fn instant_replay_shortcut_respects_bindings_and_open_overlay() {
        let unid = PhysicalKey::Unidentified(winit::keyboard::NativeKeyCode::Unidentified);
        assert_eq!(resolve_shell_key(unid, &Key::Named(NamedKey::F9)), Some(KeyCode::F9));
        assert_eq!(resolve_shell_key(unid, &Key::Named(NamedKey::F10)), Some(KeyCode::F10));
        let mut config = InputConfig::default();
        // F9 is reserved for Load State and must never collide with Instant Replay.
        assert!(!replay_shortcut_available(&config, false, KeyCode::F9));
        // F10 is the dedicated Instant Replay shortcut.
        assert!(replay_shortcut_available(&config, false, KeyCode::F10));
        assert!(!replay_shortcut_available(&config, true, KeyCode::F10));
        config.screenshot_key = Some(KeyCode::F10);
        assert!(!replay_shortcut_available(&config, false, KeyCode::F10));
        config.screenshot_key = None;
        config.bind_key(BindTarget::Button(N64Button::A), KeyCode::F10);
        assert!(!replay_shortcut_available(&config, false, KeyCode::F10));
    }

    #[test]
    fn resolve_shell_key_recovers_named_function_keys_when_physical_key_is_unidentified() {
        let unid = PhysicalKey::Unidentified(winit::keyboard::NativeKeyCode::Unidentified);
        assert_eq!(
            resolve_shell_key(unid, &Key::Named(NamedKey::F1)),
            Some(KeyCode::F1)
        );
        assert_eq!(
            resolve_shell_key(unid, &Key::Named(NamedKey::F2)),
            Some(KeyCode::F2)
        );
        assert_eq!(
            resolve_shell_key(unid, &Key::Named(NamedKey::F3)),
            Some(KeyCode::F3)
        );
        assert_eq!(
            resolve_shell_key(unid, &Key::Named(NamedKey::F5)),
            Some(KeyCode::F5)
        );
        assert_eq!(
            resolve_shell_key(PhysicalKey::Code(KeyCode::KeyA), &Key::Named(NamedKey::F1)),
            Some(KeyCode::KeyA)
        );
    }

    #[test]
    fn netplay_lobby_fails_closed_without_faking_transport_and_locks_under_cli_session() {
        let mut lobby = NetplayLobbyState::new("ws://127.0.0.1:8787".to_owned());
        assert_eq!(lobby.status, NetplayStatus::Idle);
        assert!(lobby.host_owns_p1);

        for cmd in [
            fn64_ui::UiCommand::NetplayHost,
            fn64_ui::UiCommand::NetplayJoin,
            fn64_ui::UiCommand::NetplayDisconnect,
            fn64_ui::UiCommand::NetplaySwapPortOwnership,
            fn64_ui::UiCommand::NetplayExportDesyncReplay,
        ] {
            lobby.apply_ui_command(&cmd);
            assert_eq!(lobby.status, NetplayStatus::Idle);
            assert!(lobby.host_owns_p1);
            assert!(lobby
                .status_detail
                .as_deref()
                .unwrap()
                .contains("Couch Room drawer"));
        }

        lobby.mark_cli_session_active();
        assert!(lobby.snapshot().locked);
        assert_eq!(lobby.status, NetplayStatus::Connected);
        let original_mode = lobby.mode;
        let original_delay = lobby.input_delay_polls;
        for cmd in [
            fn64_ui::UiCommand::NetplayHost,
            fn64_ui::UiCommand::NetplaySwapPortOwnership,
            fn64_ui::UiCommand::NetplaySetMode(NetplayMode::DirectLan),
            fn64_ui::UiCommand::NetplaySetDelayPolls(7),
            fn64_ui::UiCommand::NetplaySetRoomCode("ZZZZZZ".to_owned()),
        ] {
            lobby.status_detail = None;
            lobby.apply_ui_command(&cmd);
            assert_eq!(lobby.status, NetplayStatus::Connected);
            assert_eq!(lobby.mode, original_mode);
            assert_eq!(lobby.input_delay_polls, original_delay);
            assert!(lobby.host_owns_p1);
            assert!(lobby.status_detail.as_deref().unwrap().contains("locked"));
        }
    }

    #[test]
    fn input_visualizer_toggle_updates_video_config_and_overlay_activity_even_during_netplay() {
        let overlay = Overlay::new();
        let mut config = InputConfig {
            persist: false,
            ..InputConfig::default()
        };
        let mut video = VideoConfig {
            persist: false,
            ..VideoConfig::default()
        };
        let mut audio = crate::audio_config::AudioConfig {
            persist: false,
            ..crate::audio_config::AudioConfig::default()
        };

        assert!(!overlay.active(&video));
        let restart = apply_commands_with_lock(
            &[fn64_ui::UiCommand::SetInputVisualizerVisible(true)],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            None,
            true,
        );
        assert!(!restart);
        assert!(video.input_overlay_visible());
        assert!(overlay.active(&video));

        let restart = apply_commands_with_lock(
            &[fn64_ui::UiCommand::SetInputVisualizerVisible(false)],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            None,
            true,
        );
        assert!(!restart);
        assert!(!video.input_overlay_visible());
        assert!(!overlay.active(&video));
    }

    #[test]
    fn frame_rate_ui_command_and_compatibility_snapshot_work_for_all_four_targets() {
        let interp = fn64_render_wgpu::PresentationInterpolationControl::new();
        let mut config = scratch_config();
        let mut video = VideoConfig {
            persist: false,
            interpolation_control: Some(interp.clone()),
            ..VideoConfig::default()
        };
        let mut audio = crate::audio_config::AudioConfig {
            persist: false,
            ..crate::audio_config::AudioConfig::default()
        };

        // Simulate observed 60 Hz native cadence over one full initial lock
        // window (30 NTSC fields) so 30 Hz emits a Warning.
        for field in 1..=30u64 {
            interp.record_vi_field(
                fn64_render_wgpu::ViSwapCount::new(field),
                fn64_render_wgpu::ViStandard::Ntsc60,
            );
        }
        interp.record_scene_pipeline(fn64_render_wgpu::SceneTransformPipeline::Hle3d {
            active_3d_matrices: std::num::NonZeroU32::new(6).unwrap(),
            cpu_skinned_churn: fn64_render_wgpu::VertexChurnPercent::ZERO,
            framebuffer_feedback: false,
            correspondence_unstable: false,
        });
        interp.record_vi_field(
            fn64_render_wgpu::ViSwapCount::new(31),
            fn64_render_wgpu::ViStandard::Ntsc60,
        );

        assert!(shortcut_unbound(&config, KeyCode::F6));
        let restart = apply_commands_with_lock(
            &[fn64_ui::UiCommand::SetFrameRateTarget(
                fn64_ui::FrameRateTarget::Hz30,
            )],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            None,
            true,
        );
        assert!(!restart);
        assert_eq!(video.effective_frame_rate(), FrameRateTarget::Hz30);
        assert_eq!(
            interp.frame_rate_target(),
            fn64_render_wgpu::FrameRateTarget::Hz30
        );

        let snap = build_snapshot(
            &config,
            &video,
            false,
            fn64_ui::AudioSnapshot::default(),
            fn64_ui::NetplaySnapshot::default(),
            None,
            (0.0, 0.0),
            None,
            None,
            &[],
            false,
            None,
        );
        assert!(snap.video.interpolation_supported);
        assert_eq!(snap.video.frame_rate_target, fn64_ui::FrameRateTarget::Hz30);
        assert!(matches!(
            snap.video.frame_rate_compatibility,
            fn64_ui::FrameRateCompatibility::Warning(
                fn64_ui::FrameRateCompatibilityWarning::TargetBelowObservedCadence {
                    target: fn64_ui::FrameRateTarget::Hz30,
                    ..
                }
            )
        ));

        // In Slice 1 (sub-frame interpolation inactive), 120 Hz on a 60 Hz HLE
        // 3D title honestly reports LimitedToNativeMotion(Hle3dReadyInterpolationInactive),
        // switching to Supported only once SubframeInterpolationState::Active is enabled.
        apply_commands_with_lock(
            &[fn64_ui::UiCommand::SetFrameRateTarget(
                fn64_ui::FrameRateTarget::Hz120,
            )],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            None,
            true,
        );
        assert!(matches!(
            video.frame_rate_compatibility(),
            fn64_render_wgpu::FrameRateCompatibility::LimitedToNativeMotion(
                fn64_render_wgpu::NativeMotionLimitReason::Hle3dReadyInterpolationInactive { .. }
            )
        ));
        interp.set_subframe_interpolation_state(fn64_render_wgpu::SubframeInterpolationState::Active);
        assert!(matches!(
            video.frame_rate_compatibility(),
            fn64_render_wgpu::FrameRateCompatibility::Supported { .. }
        ));
    }

    #[test]
    fn f3_overlay_input_snapshot_and_commands_respect_per_game_profile_and_preserve_other_roms() {
        let rom_a = "e".repeat(64);
        let rom_b = "f".repeat(64);
        let mut config = scratch_config();
        let mut video = VideoConfig {
            persist: false,
            ..VideoConfig::default()
        };
        let mut audio = scratch_audio();

        // Save a distinct per-game profile for ROM B.
        config.set_active_game(Some(rom_b.clone()));
        config.enable_active_game_profile();
        config.bind_key(crate::input_map::BindTarget::Button(N64Button::A), KeyCode::KeyM);
        config.set_deadzone(0.31);

        // Activate ROM A with per-game overrides and check F1 build_snapshot reads effective values.
        config.set_active_game(Some(rom_a.clone()));
        config.enable_active_game_profile();
        config.bind_key(crate::input_map::BindTarget::Button(N64Button::A), KeyCode::KeyC);
        config.bind_key(
            crate::input_map::BindTarget::Stick(StickDir::Up),
            KeyCode::ArrowUp,
        );
        config.bind_pad(N64Button::Start, gilrs::Button::East);
        apply_commands(
            &[fn64_ui::UiCommand::SetDeadzone {
                deadzone: 0.27,
                commit: false,
            }],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            None,
        );

        let snap = build_snapshot(
            &config,
            &video,
            false,
            fn64_ui::AudioSnapshot::default(),
            fn64_ui::NetplaySnapshot::default(),
            None,
            (0.0, 0.0),
            None,
            None,
            &[],
            false,
            None,
        );
        let a_idx = fn64_ui::N64Button::ALL
            .iter()
            .position(|b| *b == fn64_ui::N64Button::A)
            .unwrap();
        let start_idx = fn64_ui::N64Button::ALL
            .iter()
            .position(|b| *b == fn64_ui::N64Button::Start)
            .unwrap();
        let up_idx = fn64_ui::StickDir::ALL
            .iter()
            .position(|d| *d == fn64_ui::StickDir::Up)
            .unwrap();
        assert_eq!(snap.input.key_button_labels[a_idx].as_deref(), Some("C"));
        assert_eq!(
            snap.input.key_stick_labels[up_idx].as_deref(),
            Some("ArrowUp")
        );
        assert_eq!(snap.input.pad_button_labels[start_idx].as_deref(), Some("East"));
        assert!((snap.input.deadzone - 0.27).abs() < 1e-6);
        // Global deadzone stays untouched at 0.15.
        assert!((config.deadzone - 0.15).abs() < 1e-6);

        // RestoreInputDefaults resets ROM A's profile cleanly while preserving ROM B's profile.
        apply_commands(
            &[fn64_ui::UiCommand::RestoreInputDefaults],
            &mut config,
            &mut video,
            &mut audio,
            None,
            true,
            None,
        );
        assert!(!config.has_active_game_profile());
        config.set_active_game(Some(rom_b));
        assert!(config.has_active_game_profile());
        assert_eq!(config.button_for_key(KeyCode::KeyM), Some(crate::input_map::BTN_A));
        assert!((config.effective_deadzone() - 0.31).abs() < 1e-6);
    }
}

//! The in-game Couch Drawer: `fn64-ui`'s [`CouchUi`] plus the host state it
//! renders. [`Presenter`](crate::present::Presenter) owns one so every path
//! that presents the game boxes the frame and paints the drawer alike.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use fn64_net::room::{RoomLinkClient, RoomStatus, RoomView};
#[cfg(test)]
use fn64_ui::couch::DrawerTab;
use fn64_ui::couch::{
    AccessoriesState, ChatLine, ControllerStudioState, ControlsState, CouchCommand, CouchPort,
    CouchUi, EngineMode, EnhancementsState, GameAspect, GameSnapshot, HdCoverageStats,
    InputGlyphSet, InternalResolution, LatencyPresetChoice, LatencyState, LiveStats, NativeStatus,
    OfflineCheatsState, PortOccupant, PresentModeOption, SaveChipChoice, SaveStateBindings,
    SaveStates, SaveStatesAvailability, SlotCardState, StateSlot, Toast, UndoBanner, ViewFilter,
    ViewportRect, VisualsState,
};
use fn64_ui::PreparedOverlayPaint;

use crate::audio_config::LatencyPreset;
use crate::leave::Warnings;
use crate::present::NegotiatedPresentMode;
use crate::room_ui::{room_command, RoomScreen};
use crate::save_preview::{format_absolute_utc, format_play_time, PreviewSampler, Thumbnail};
use crate::save_states::{age, BoardAvailability, BoardSnapshot, Notice, SaveStateBoard};
use crate::stack::{HudSample, ScaleFallbackReason};
use crate::video_config::{
    CrtMode, DisplayFilter, FrameShape, PresentModePreference, RenderResolution, VideoConfig,
};

const NOTE_HISTORY: usize = 20;
const TOAST_TIME: Duration = Duration::from_secs(2);
/// Failures say why, so they stay long enough to read.
const FAILED_TOAST_TIME: Duration = Duration::from_secs(5);
/// Rolling window for presented host FPS (2 Hz cadence, smooth against single-frame jitter).
const FPS_WINDOW: Duration = Duration::from_millis(500);
/// Side-panel live stats refresh interval (4 Hz: readable and zero-jank).
const STATS_REFRESH: Duration = Duration::from_millis(250);

/// Host facts the drawer shows that the dock does not own.
pub struct DockHost<'a> {
    pub diagnostics: fn64_ui::model::DiagnosticStatus<'a>,
    pub game_title: Option<&'a str>,
    pub video: &'a VideoConfig,
    pub presets: &'a crate::video_config::PresetHistory,
    pub textures: Option<fn64_ui::couch::LocalTextures<'a>>,
    pub port_mask: u8,
    pub save_chip: Option<&'a str>,
    pub engine: EngineMode,
    pub native: NativeStatus<'a>,
    pub native_elapsed: Option<Duration>,
    pub native_unavailable_note: Option<&'a str>,
    pub automatic_native: Option<bool>,
    pub in_match: bool,
    pub save_states: &'a SaveStateBoard,
    pub state_slot: StateSlot,
    pub save_bindings: SaveStateBindings<'a>,
    pub timing_sample: Option<HudSample>,
    pub actual_scale: u32,
    pub scale_fallback: Option<ScaleFallbackReason>,
    pub predicted_raster: Option<(u32, u32)>,
    pub auto_scale_capped: bool,
    pub hd_coverage: Option<HdCoverageStats>,
    pub latency_preset: LatencyPreset,
    pub game_audio: Option<fn64_ui::couch::GameAudio>,
    pub audio_underrun_events: Option<u64>,
    pub negotiated_present_mode: NegotiatedPresentMode,
    pub max_frame_latency: u32,
    pub supported_present_modes: &'a [NegotiatedPresentMode],
    pub controls: Option<ControlsState<'a>>,
    pub accessories: Option<AccessoriesState<'a>>,
    pub smooth_motion: Option<fn64_ui::couch::SmoothMotionState<'a>>,
    pub enhancements: Option<EnhancementsState<'a>>,
    pub controller_studio: Option<ControllerStudioState<'a>>,
    pub auto_save_enabled: bool,
    pub auto_save_card: Option<SlotCardState<'a>>,
    pub auto_save_unloadable_reason: Option<fn64_ui::couch::UnloadableReason>,
    pub save_chip_choice: Option<SaveChipChoice>,
    pub save_chip_restart_required: bool,
    pub offline_cheats: Option<OfflineCheatsState<'a>>,
    pub glyph_set: InputGlyphSet,
    pub graphics_backend: Option<&'a str>,
    pub standalone_mode: bool,
    pub quick_chat_key_label: Option<&'a str>,
}

/// Owning host subsystem for additional [`CouchCommand`] variants so
/// `room_ui`, `input_presets`, `save_states`, `screenshot`, and `video_config`
/// can route commands independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandRoute {
    RoomUi,
    InputPresets,
    SaveStates,
    Screenshot,
    VideoConfig,
}

/// Classify an additional [`CouchCommand`] into its owning host
/// subsystem. Returns `None` for existing commands handled directly by host
/// paths.
pub const fn classify_additive_command(command: &CouchCommand) -> Option<CommandRoute> {
    match command {
        CouchCommand::CompleteFtue
        | CouchCommand::SkipFtue
        | CouchCommand::OpenJoinModal
        | CouchCommand::CloseJoinModal
        | CouchCommand::ConfirmCustomRelay(_) => Some(CommandRoute::RoomUi),

        CouchCommand::SelectControllerPreset(_)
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
        | CouchCommand::ClearStickKeyBinding(_) => Some(CommandRoute::InputPresets),

        CouchCommand::SetAutoSaveEnabled(_)
        | CouchCommand::LoadAutoSave
        | CouchCommand::ExportBatterySave => Some(CommandRoute::SaveStates),

        CouchCommand::CaptureScreenshot => Some(CommandRoute::Screenshot),

        CouchCommand::SetAnisotropic16x(_)
        | CouchCommand::SetDeband32Bit(_)
        | CouchCommand::SetFloatPrecision(_)
        | CouchCommand::SetRemasterLighting(_)
        | CouchCommand::SetHudSpriteUpscale(_)
        | CouchCommand::SetMsaa(_)
        | CouchCommand::SetUiScaleMode(_) => Some(CommandRoute::VideoConfig),

        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct PublishedLiveStats {
    present_fps: Option<f32>,
    vi_fps: Option<f32>,
    frame_time_ms: Option<f32>,
    requested_scale: u32,
    actual_scale: u32,
    scale_fallback: Option<ScaleFallbackReason>,
    auto_scale: bool,
    predicted_raster: Option<(u32, u32)>,
    raster_budget_capped: bool,
    hd_coverage: Option<HdCoverageStats>,
    negotiated_present_mode: Option<&'static str>,
    max_frame_latency: Option<u32>,
    latency_preset_label: Option<&'static str>,
    audio_underrun_delta: Option<u64>,
    graphics_backend: Option<&'static str>,
}

impl PublishedLiveStats {
    fn as_ui(self) -> LiveStats<'static> {
        LiveStats {
            present_fps: self.present_fps,
            vi_fps: self.vi_fps,
            frame_time_ms: self.frame_time_ms,
            requested_scale: self.requested_scale,
            actual_scale: self.actual_scale,
            recovery: match self.scale_fallback {
                Some(ScaleFallbackReason::WarmingUp(progress)) => Some(progress),
                _ => None,
            },
            scale_fallback_reason: self.scale_fallback.map(ScaleFallbackReason::label),
            auto_scale: self.auto_scale,
            predicted_raster: self.predicted_raster,
            raster_budget_capped: self.raster_budget_capped,
            hd_coverage: self.hd_coverage,
            negotiated_present_mode: self.negotiated_present_mode,
            max_frame_latency: self.max_frame_latency,
            latency_preset_label: self.latency_preset_label,
            audio_underrun_delta: self.audio_underrun_delta,
            graphics_backend: self.graphics_backend,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct LiveStatsInput {
    present_fps: Option<f32>,
    timing: Option<HudSample>,
    requested_scale: u32,
    actual_scale: u32,
    scale_fallback: Option<ScaleFallbackReason>,
    auto_scale: bool,
    predicted_raster: Option<(u32, u32)>,
    raster_budget_capped: bool,
    hd_coverage: Option<HdCoverageStats>,
    negotiated_present_mode: Option<&'static str>,
    max_frame_latency: Option<u32>,
    latency_preset_label: Option<&'static str>,
    audio_underrun_delta: Option<u64>,
    graphics_backend: Option<&'static str>,
}

/// Throttles side-panel stats publication to [`STATS_REFRESH`] (4 Hz) so
/// live telemetry never churns UI strings at 60 Hz or hurts frame pacing.
#[derive(Debug, Default)]
struct LiveStatsThrottle {
    last_published: Option<Instant>,
    published: PublishedLiveStats,
    publishes: u64,
}

impl LiveStatsThrottle {
    fn sample(&mut self, visible: bool, now: Instant, input: LiveStatsInput) -> LiveStats<'static> {
        if !visible {
            return self.published.as_ui();
        }
        let immediate_change = self.last_published.is_some()
            && (self.published.requested_scale != input.requested_scale
                || self.published.auto_scale != input.auto_scale
                || self.published.negotiated_present_mode != input.negotiated_present_mode
                || self.published.max_frame_latency != input.max_frame_latency
                || self.published.latency_preset_label != input.latency_preset_label);
        let due = self
            .last_published
            .is_none_or(|last| now.duration_since(last) >= STATS_REFRESH);
        if due || immediate_change {
            self.last_published = Some(now);
            self.published = PublishedLiveStats {
                present_fps: input.present_fps,
                vi_fps: input.timing.map(|s| s.fps as f32),
                frame_time_ms: input.timing.map(|s| s.interval_p50_ms as f32),
                requested_scale: input.requested_scale,
                actual_scale: input.actual_scale,
                scale_fallback: (input.requested_scale > 1
                    && input.actual_scale < input.requested_scale)
                    .then_some(input.scale_fallback)
                    .flatten(),
                auto_scale: input.auto_scale,
                predicted_raster: input.predicted_raster,
                raster_budget_capped: input.raster_budget_capped,
                hd_coverage: input.hd_coverage,
                negotiated_present_mode: input.negotiated_present_mode,
                max_frame_latency: input.max_frame_latency,
                latency_preset_label: input.latency_preset_label,
                audio_underrun_delta: input.audio_underrun_delta,
                graphics_backend: input.graphics_backend,
            };
            self.publishes += 1;
        }
        self.published.as_ui()
    }
}

/// Tracks underrun event delta relative to the currently active latency preset
/// so switching Safe <-> Low gives a clean `+0` baseline for comparison.
#[derive(Debug, Default)]
struct UnderrunDeltaTracker {
    active_preset: Option<LatencyPreset>,
    baseline_events: u64,
}

impl UnderrunDeltaTracker {
    fn observe(&mut self, preset: LatencyPreset, total_events: Option<u64>) -> Option<u64> {
        let total = total_events?;
        if self.active_preset != Some(preset) {
            self.active_preset = Some(preset);
            self.baseline_events = total;
        }
        Some(total.saturating_sub(self.baseline_events))
    }
}


/// The board's notices, each in turn for its full time.
#[derive(Default)]
struct Toasts {
    notice: Option<(Notice, Instant)>,
}

impl Toasts {
    fn advance(&mut self, now: Instant, board: &SaveStateBoard) {
        let still_up = self.notice.as_ref().is_some_and(|(notice, since)| {
            let time = if notice.failed { FAILED_TOAST_TIME } else { TOAST_TIME };
            now.duration_since(*since) < time
        });
        if !still_up {
            self.notice = board.take_notice().map(|notice| (notice, now));
        }
    }

    /// The notice that is up. It ends by itself, so a frame must follow.
    fn shown(&self) -> Option<Toast<'_>> {
        self.notice.as_ref().map(|(notice, _)| Toast {
            text: &notice.text,
            failed: notice.failed,
        })
    }
}

/// Everything the player must know until its cause is gone, the worst first.
fn standing_warning(board: &BoardSnapshot) -> Option<String> {
    let texts: Vec<&str> = board.warnings.values().map(AsRef::as_ref).collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

pub struct CouchDock {
    ui: CouchUi,
    prepared: Option<PreparedOverlayPaint>,
    suspended: bool,
    wait_for_talk_release: bool,
    /// The app that launched this game for a room's match.
    room: Option<RoomLinkClient>,
    shown: Option<Arc<RoomView>>,
    /// This game's own messages, listed after the room's.
    notes: Vec<String>,
    muted: bool,
    deafened: bool,
    frames: u32,
    frames_since: Instant,
    fps: Option<f32>,
    stats: LiveStatsThrottle,
    underruns: UnderrunDeltaTracker,
    toasts: Toasts,
    /// What the prepared frame says. Nothing while suspended.
    warnings: Warnings,
    preview: PreviewSampler,
}

fn crop_for_seat(seat: Option<usize>, players: usize) -> fn64_render_wgpu::SoloScreenCrop {
    use fn64_render_wgpu::SoloScreenCrop::*;
    match (seat, players) {
        (Some(0), 2) => Split2pTop,
        (Some(1), 2) => Split2pBottom,
        (Some(0), 3..=4) => QuadP1,
        (Some(1), 3..=4) => QuadP2,
        (Some(2), 3..=4) => QuadP3,
        (Some(3), 3..=4) => QuadP4,
        _ => Off,
    }
}

impl CouchDock {
    pub fn auto_crop(&self) -> fn64_render_wgpu::SoloScreenCrop {
        let Some(view) = self
            .shown
            .as_ref()
            .filter(|view| view.status == RoomStatus::Open)
        else {
            return Default::default();
        };
        let seat = view
            .member(view.me)
            .and_then(|member| member.seat)
            .map(|seat| seat.index());
        let players = view
            .members
            .iter()
            .filter(|member| member.seat.is_some())
            .count();
        crop_for_seat(seat, players)
    }

    pub fn new(room: Option<RoomLinkClient>) -> Self {
        Self {
            ui: CouchUi::new(),
            prepared: None,
            suspended: false,
            wait_for_talk_release: false,
            room,
            shown: None,
            notes: Vec::new(),
            muted: false,
            deafened: false,
            frames: 0,
            frames_since: Instant::now(),
            fps: None,
            stats: LiveStatsThrottle::default(),
            underruns: UnderrunDeltaTracker::default(),
            toasts: Toasts::default(),
            warnings: Warnings::new(),
            preview: PreviewSampler::default(),
        }
    }

    pub fn in_room(&self) -> bool {
        self.room.is_some()
    }

    /// Whether the room looks different since the last call.
    pub fn take_room_change(&mut self) -> bool {
        let Some(room) = &self.room else {
            return false;
        };
        let latest = room.view();
        let same = match (&latest, &self.shown) {
            (Some(latest), Some(shown)) => Arc::ptr_eq(latest, shown),
            (latest, shown) => latest.is_none() && shown.is_none(),
        };
        self.shown = latest;
        let lost = !room.is_connected();
        if lost {
            self.room = None;
            self.shown = None;
            self.note("The fn64 window that runs this room has closed.");
        }
        lost || !same
    }

    /// The link others can join with.
    pub fn invite(&self) -> Option<String> {
        self.shown.as_ref().map(|view| view.invite.clone())
    }

    /// Pass a command on when it is the room's to handle.
    pub fn send_to_room(&mut self, command: &CouchCommand) -> bool {
        let (Some(room), Some(command)) = (&self.room, room_command(command)) else {
            return false;
        };
        if let Err(error) = room.send(&command) {
            let text = format!("The room did not get that: {error}");
            self.note(&text);
        }
        true
    }

    /// Classify each additional command
    /// variant to its owning host subsystem (`room_ui`, `input_presets`,
    /// `save_states`, `screenshot`, `video_config`).
    pub fn route_additive_command(&mut self, command: &CouchCommand) -> Option<CommandRoute> {
        classify_additive_command(command)
    }

    /// Route a window event. `true` means the game and shell must not see it.
    pub fn on_window_event(&mut self, event: &winit::event::WindowEvent, scale: f32) -> bool {
        if matches!(event, winit::event::WindowEvent::Focused(false)) {
            self.ui.on_window_event(event, scale);
            self.release_push_to_talk();
            return false;
        }
        !self.suspended && self.ui.on_window_event(event, scale)
    }

    fn release_push_to_talk(&mut self) {
        self.wait_for_talk_release |= self.ui.sync_gamepad_ptt(false);
        // The UI queues its release for the next frame, which may never run.
        self.send_to_room(&CouchCommand::SetPushToTalk(false));
    }

    /// Hide the drawer and give the game the whole window (settings overlay).
    pub fn set_suspended(&mut self, suspended: bool) {
        if suspended && !self.suspended {
            self.on_window_event(&winit::event::WindowEvent::Focused(false), 1.0);
        }
        self.suspended = suspended;
        if suspended {
            self.warnings.clear();
        }
    }

    pub fn showing_visuals(&self) -> bool {
        !self.suspended && self.ui.quick_subview_wants_textures()
    }

    pub fn open_saves_tab(&mut self) {
        self.ui.open_saves_subview();
    }

    pub fn open_visuals_tab(&mut self) {
        self.ui.open_display_subview();
    }

    /// Always `false`: the overlaid right-edge Command Rail never docks beside
    /// or shrinks the gameplay viewport.
    pub fn docked_visible(&self) -> bool {
        false
    }

    /// Sync the effective unbound keyboard Quick-Chat shortcut into the UI.
    pub fn set_quick_chat_key(&mut self, key: Option<winit::keyboard::KeyCode>) {
        self.ui.set_quick_chat_key(key);
    }

    /// True when the ephemeral in-game Quick-Chat composer is open.
    pub fn quick_chat_open(&self) -> bool {
        !self.suspended && self.ui.quick_chat_open()
    }

    /// True when the overlaid right-edge `Esc` Command Rail is visible.
    pub fn quick_visible(&self) -> bool {
        !self.suspended && self.ui.quick_drawer_open()
    }

    /// Toggle the overlaid right-edge `Esc` Command Rail.
    /// Returns the new open state.
    pub fn toggle_quick_drawer(&mut self) -> bool {
        self.ui.toggle_quick_drawer();
        self.ui.quick_drawer_open()
    }

    pub fn sync_gamepad_ptt(&mut self, held: bool, focused: bool) -> bool {
        // Losing focus does not mean the physical button was released.
        self.wait_for_talk_release =
            held && (self.wait_for_talk_release || self.suspended || !focused);
        self.ui
            .sync_gamepad_ptt(self.quick_visible() && held && !self.wait_for_talk_release)
    }

    /// Route a gamepad UI navigation event into the Command Rail.
    /// Returns `true` when consumed.
    pub fn handle_gamepad_nav(&mut self, event: fn64_ui::GamepadNavEvent) -> bool {
        !self.suspended && self.ui.handle_gamepad_nav(event)
    }

    /// True when the overlaid Command Rail is visible.
    pub fn visible(&self) -> bool {
        self.quick_visible()
    }

    /// True only while the Save States sub-panel with live preview is visible.
    pub fn wants_live_preview(&self) -> bool {
        !self.suspended && self.ui.quick_subview_wants_live_preview()
    }

    /// Sample the live "now" preview if the Save States sub-panel is open and
    /// the 2 Hz rate limit allows it. Closed rail => zero thumbnail work.
    pub fn sample_preview<'a>(
        &mut self,
        now: Instant,
        frame_seq: u64,
        capture: impl FnOnce() -> Option<(u32, u32, Cow<'a, [u8]>)>,
    ) -> bool {
        self.preview
            .maybe_sample(self.wants_live_preview(), now, frame_seq, capture)
    }

    #[cfg(test)]
    pub(crate) fn preview_sample_count(&self) -> u64 {
        self.preview.sample_count()
    }

    #[cfg(test)]
    pub(crate) fn select_drawer_tab(&mut self, tab: DrawerTab) {
        self.ui.select_drawer_tab(tab);
    }

    #[cfg(test)]
    pub(crate) fn set_drawer_open(&mut self, open: bool) {
        self.ui.set_drawer_open(open);
    }

    /// Always `None`: opening the overlaid `Esc` Command Rail never resizes or
    /// re-letterboxes the full-bleed gameplay viewport.
    pub fn game_area(&self, _surface: (u32, u32), _shape: FrameShape) -> Option<ViewportRect> {
        None
    }

    pub fn replay_toast(&mut self, result: Result<String, String>) {
        let failed = result.is_err();
        let text = result.unwrap_or_else(|message| message);
        self.toasts.notice = Some((Notice { text, failed }, Instant::now()));
    }

    /// Report something the drawer cannot do, where the player will see it.
    pub fn note(&mut self, text: &str) {
        println!("[fn64-shell] couch: {text}");
        if self.notes.len() == NOTE_HISTORY {
            self.notes.remove(0);
        }
        self.notes.push(text.to_owned());
    }

    /// The warnings the player sees once the prepared frame is on screen.
    pub fn warnings(&self) -> &Warnings {
        &self.warnings
    }

    /// Count one freshly presented guest frame.
    pub fn count_frame(&mut self) {
        self.count_frame_at(Instant::now());
    }

    fn count_frame_at(&mut self, now: Instant) {
        self.frames += 1;
        let elapsed = now.saturating_duration_since(self.frames_since);
        if elapsed >= FPS_WINDOW {
            self.fps = Some(self.frames as f32 / elapsed.as_secs_f32());
            self.frames = 0;
            self.frames_since = now;
        }
    }

    /// Run one drawer frame and prepare its paint for the next presentation.
    /// The `bool` asks for another redraw.
    pub fn run(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        size: (u32, u32),
        scale: f32,
        host: &DockHost<'_>,
    ) -> (Vec<CouchCommand>, bool) {
        if self.suspended {
            self.prepared = None;
            return (Vec::new(), false);
        }
        let screen = self
            .shown
            .as_ref()
            .filter(|view| view.status == RoomStatus::Open)
            .map(|view| RoomScreen::new(Arc::clone(view)));
        let members = screen.as_ref().map(RoomScreen::members).unwrap_or_default();
        let input_devices = screen
            .as_ref()
            .map(RoomScreen::input_devices)
            .unwrap_or_default();
        let mut chat = screen.as_ref().map(RoomScreen::chat).unwrap_or_default();
        chat.extend(self.notes.iter().map(|text| ChatLine {
            author: "",
            text,
            seat: None,
            received_at_unix_secs: 0,
        }));
        let names = ["You", "Player 2", "Player 3", "Player 4"];
        let local = std::array::from_fn(|port| {
            if host.port_mask & (1 << port) == 0 {
                CouchPort::default()
            } else {
                CouchPort {
                    occupant: PortOccupant::Local,
                    name: names[port],
                    ready: true,
                    ..CouchPort::default()
                }
            }
        });
        self.toasts.advance(Instant::now(), host.save_states);
        let now = SystemTime::now();
        let board = host.save_states.snapshot();
        let card_text: [Option<(String, String, Option<String>)>; 4] =
            board.slots.each_ref().map(|slot| {
                slot.as_ref().map(|info| {
                    (
                        age(info.saved_at, now),
                        format_absolute_utc(info.saved_at),
                        info.play_time_secs.map(format_play_time),
                    )
                })
            });
        let live_play_time = board.live_play_time_secs.map(format_play_time);
        let cards = StateSlot::ALL.map(|slot| {
            let idx = slot.index();
            let thumb = board.slots[idx]
                .as_ref()
                .and_then(|s| s.thumbnail.as_ref())
                .map(Thumbnail::as_ui);
            if let Some((pending_slot, op)) = board.pending_slot {
                if pending_slot == slot {
                    return SlotCardState::Loading {
                        thumbnail: thumb,
                        status: op.status_label(),
                    };
                }
            }
            match (&board.slots[idx], &card_text[idx]) {
                (Some(info), Some((rel, abs, play_time))) => SlotCardState::Filled {
                    thumbnail: thumb,
                    relative_time: rel.as_str(),
                    absolute_time: abs.as_str(),
                    play_time: play_time.as_deref(),
                    loadable: info.loadable,
                },
                _ => SlotCardState::Empty,
            }
        });
        let availability = match &board.availability {
            BoardAvailability::Available => SaveStatesAvailability::Available,
            BoardAvailability::Unavailable(reason) => SaveStatesAvailability::Unavailable {
                reason: reason.as_str(),
            },
        };
        let undo_banner = board.undo_banner.as_ref().map(|b| UndoBanner {
            label: b.label.as_str(),
            can_undo: b.can_undo,
            can_redo: b.can_redo,
            busy: b.busy,
        });
        let warning = standing_warning(&board);
        let underrun_delta = self
            .underruns
            .observe(host.latency_preset, host.audio_underrun_events);
        let live_stats = self.stats.sample(
            self.visible(),
            Instant::now(),
            LiveStatsInput {
                present_fps: self.fps,
                timing: host.timing_sample,
                requested_scale: host.video.effective_scale_factor(),
                actual_scale: host.actual_scale.max(1),
                scale_fallback: host.scale_fallback,
                auto_scale: host.video.is_auto_resolution(),
                predicted_raster: host.predicted_raster,
                raster_budget_capped: host.auto_scale_capped,
                hd_coverage: host.hd_coverage,
                negotiated_present_mode: Some(host.negotiated_present_mode.label()),
                max_frame_latency: Some(host.max_frame_latency),
                latency_preset_label: Some(host.latency_preset.label()),
                audio_underrun_delta: underrun_delta,
                graphics_backend: None,
            },
        );
        let mut live_stats = live_stats;
        live_stats.graphics_backend = host.graphics_backend;
        let supported_modes: Vec<PresentModeOption> = host
            .supported_present_modes
            .iter()
            .copied()
            .map(present_mode_to_ui)
            .collect();
        let latency = Some(LatencyState {
            preset: latency_preset_to_ui(host.latency_preset),
            audio_target_ms: host.latency_preset.target_depth_ms(),
            audio_available: host.game_audio.is_some(),
            audio_underrun_delta: underrun_delta,
            negotiated_present_mode: host.negotiated_present_mode.label(),
            max_frame_latency: host.max_frame_latency,
            selected_present_mode: present_mode_pref_to_ui(host.video.effective_present_mode()),
            supported_present_modes: &supported_modes,
        });
        let motion = self.showing_visuals().then(|| motion_label(host.video));
        let unloadable_reasons = StateSlot::ALL.map(|slot| {
            board.slots[slot.index()]
                .as_ref()
                .and_then(|info| info.unloadable_reason)
        });
        let snapshot = GameSnapshot {
            game_title: host.game_title,
            game_audio: host.game_audio,
            diagnostics: host.diagnostics,
            save_states: Some(SaveStates {
                availability,
                active: host.state_slot,
                bindings: host.save_bindings,
                live_preview: self.preview.current().map(Thumbnail::as_ui),
                live_play_time: live_play_time.as_deref(),
                cards,
                unloadable_reasons,
                undo_banner,
                undo_depth: board.undo_depth,
                redo_depth: board.redo_depth,
                history_note: board.history_note.as_deref(),
            }),
            warning: warning.as_deref(),
            toast: self.toasts.shown(),
            ports: screen.as_ref().map_or(local, RoomScreen::ports),
            room: screen
                .as_ref()
                .map(|screen| screen.info(&members, &input_devices)),
            chat: &chat,
            muted: screen.as_ref().map_or(self.muted, RoomScreen::voice_muted),
            deafened: screen
                .as_ref()
                .map_or(self.deafened, RoomScreen::voice_deafened),
            save_chip: host.save_chip,
            fps: self.fps,
            engine: host.engine,
            native: host.native,
            native_elapsed: host.native_elapsed,
            native_unavailable_note: host.native_unavailable_note,
            automatic_native: host.automatic_native,
            in_match: host.in_match,
            visuals: visuals(
                host.video,
                host.predicted_raster,
                host.auto_scale_capped,
                host.negotiated_present_mode,
                host.supported_present_modes,
            ),
            latency,
            motion: motion.as_deref(),
            smooth_motion: host.smooth_motion,
            preset_message: host.presets.message.as_deref(),
            can_restore: host.presets.can_restore(),
            textures: host.textures,
            export: fn64_ui::couch::ExportStatus::Unavailable {
                reason: "This build has no standalone app packager.",
            },
            live_stats: Some(live_stats),
            controls: host.controls,
            accessories: host.accessories.clone(),
            enhancements: host.enhancements,
            controller_studio: host.controller_studio,
            auto_save_enabled: host.auto_save_enabled,
            auto_save_card: host.auto_save_card,
            auto_save_unloadable_reason: host.auto_save_unloadable_reason,
            save_chip_choice: host.save_chip_choice,
            save_chip_restart_required: host.save_chip_restart_required,
            offline_cheats: host.offline_cheats,
            glyph_set: host.glyph_set,
            standalone_mode: host.standalone_mode,
            quick_chat_key_label: host.quick_chat_key_label,
            now_unix_secs: SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            ..GameSnapshot::default()
        };
        self.ui.set_ui_scale_mode(host.video.ui_scale);
        let frame = self.ui.run_game(size, scale, &snapshot);
        for command in &frame.commands {
            match command {
                CouchCommand::SetMuted(muted) => self.muted = *muted,
                CouchCommand::SetDeafened(deafened) => self.deafened = *deafened,
                _ => {}
            }
        }
        self.warnings = board.warnings;
        self.prepared =
            Some(
                self.ui
                    .prepare_gpu_frame(device, queue, format, frame.full_output, size),
            );
        (
            frame.commands,
            frame.needs_immediate_repaint || self.toasts.shown().is_some(),
        )
    }

    pub(crate) fn encode(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
    ) {
        if let (false, Some(prepared)) = (self.suspended, &self.prepared) {
            self.ui
                .encode_gpu_frame(device, queue, encoder, target, prepared);
        }
    }

    /// Retire the prepared frame after submission, or after a skipped one.
    pub(crate) fn finish(&mut self) {
        if let Some(prepared) = self.prepared.take() {
            self.ui.finish_gpu_frame(prepared);
        }
    }
}

fn latency_preset_to_ui(preset: LatencyPreset) -> LatencyPresetChoice {
    match preset {
        LatencyPreset::Safe => LatencyPresetChoice::Safe,
        LatencyPreset::Low => LatencyPresetChoice::Low,
    }
}

fn present_mode_to_ui(mode: NegotiatedPresentMode) -> PresentModeOption {
    match mode {
        NegotiatedPresentMode::Fifo => PresentModeOption::Fifo,
        NegotiatedPresentMode::Mailbox => PresentModeOption::Mailbox,
        NegotiatedPresentMode::FifoRelaxed => PresentModeOption::FifoRelaxed,
        NegotiatedPresentMode::Immediate => PresentModeOption::Immediate,
    }
}

fn present_mode_pref_to_ui(pref: PresentModePreference) -> PresentModeOption {
    match pref {
        PresentModePreference::Auto => PresentModeOption::Auto,
        PresentModePreference::Fifo => PresentModeOption::Fifo,
        PresentModePreference::Mailbox => PresentModeOption::Mailbox,
        PresentModePreference::FifoRelaxed => PresentModeOption::FifoRelaxed,
        PresentModePreference::Immediate => PresentModeOption::Immediate,
    }
}

fn motion_label(video: &VideoConfig) -> String {
    video
        .frame_rate_compatibility()
        .motion_readout(video.effective_frame_rate().presentation())
        .replace('\u{b7}', "/")
}

fn visuals(
    video: &VideoConfig,
    predicted_raster: Option<(u32, u32)>,
    raster_budget_capped: bool,
    negotiated_present_mode: NegotiatedPresentMode,
    supported_present_modes: &[NegotiatedPresentMode],
) -> VisualsState {
    let supports_immediate = supported_present_modes.contains(&NegotiatedPresentMode::Immediate);
    let vsync_locked = if supports_immediate {
        None
    } else if supported_present_modes.len() <= 1 {
        Some("The window uses FIFO, so V-Sync stays on.")
    } else {
        Some("Only V-Sync present modes are supported on this surface.")
    };
    VisualsState {
        solo_screen_crop: video.effective_solo_screen_crop(),
        resolution: match video.game_resolution() {
            RenderResolution::Native => InternalResolution::Original,
            RenderResolution::Double => InternalResolution::Double,
            RenderResolution::Quadruple => InternalResolution::Quadruple,
            RenderResolution::Auto => InternalResolution::Auto,
        },
        resolved_scale: video
            .is_auto_resolution()
            .then(|| video.effective_scale_factor()),
        predicted_raster,
        raster_budget_capped,
        aspect: match video.effective_widescreen_mode() {
            crate::video_config::WidescreenMode::Wide16x9 => GameAspect::Wide16x9,
            crate::video_config::WidescreenMode::Ultra21x9 => GameAspect::Ultra21x9,
            crate::video_config::WidescreenMode::Classic => {
                if video.frame_shape() == FrameShape::Stretch {
                    GameAspect::Fill
                } else {
                    GameAspect::FourThree
                }
            }
        },
        camera: match video.frame_shape() {
            FrameShape::Widescreen => Some("16:9 camera active"),
            FrameShape::Ultrawide => Some("21:9 camera active"),
            FrameShape::Original if crate::widescreen::profile_id().is_some() => {
                Some("4:3 camera active")
            }
            _ => None,
        },
        filter: match video.effective_crt() {
            CrtMode::StudioMonitor => ViewFilter::StudioMonitorCrt,
            CrtMode::ApertureGrille => ViewFilter::ApertureGrille,
            CrtMode::Scanlines => ViewFilter::CrtScanlines,
            CrtMode::Off if video.display_filter == DisplayFilter::Smooth => ViewFilter::N64Blur,
            CrtMode::Off => ViewFilter::Clean,
        },
        msaa: match video.effective_msaa() {
            crate::video_config::MsaaMode::Off => fn64_ui::MsaaMode::Off,
            crate::video_config::MsaaMode::X4 => fn64_ui::MsaaMode::X4,
        },
        instant_replay: video.replay_enabled(),
        vsync: negotiated_present_mode.is_vsync(),
        vsync_locked,
    }
}

/// Apply a drawer filter choice to the video settings.
pub fn apply_filter(video: &mut VideoConfig, filter: ViewFilter) {
    let (display, crt) = match filter {
        ViewFilter::Clean => (DisplayFilter::Sharp, CrtMode::Off),
        ViewFilter::StudioMonitorCrt => (DisplayFilter::Sharp, CrtMode::StudioMonitor),
        ViewFilter::ApertureGrille => (DisplayFilter::Sharp, CrtMode::ApertureGrille),
        ViewFilter::CrtScanlines => (DisplayFilter::Sharp, CrtMode::Scanlines),
        ViewFilter::N64Blur => (DisplayFilter::Smooth, CrtMode::Off),
    };
    video.display_filter = display;
    video.set_crt(crt);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::save_states::Warning;

    #[test]
    fn command_rail_never_resizes_the_game_viewport() {
        let mut dock = CouchDock::new(None);
        assert_eq!(dock.game_area((1920, 1080), FrameShape::Original), None);
        assert!(!dock.docked_visible());
        assert!(dock.toggle_quick_drawer());
        assert_eq!(dock.game_area((1920, 1080), FrameShape::Original), None);
        assert_eq!(dock.game_area((1280, 760), FrameShape::Widescreen), None);
        dock.set_suspended(true);
        assert_eq!(dock.game_area((1920, 1080), FrameShape::Original), None);
    }

    fn shown_at(
        toasts: &mut Toasts,
        board: &SaveStateBoard,
        now: Instant,
    ) -> Option<(String, bool)> {
        toasts.advance(now, board);
        toasts
            .shown()
            .map(|toast| (toast.text.to_owned(), toast.failed))
    }

    #[test]
    fn waiting_toasts_are_shown_one_after_another_for_their_full_time() {
        let board = SaveStateBoard::default();
        let mut toasts = Toasts::default();
        let start = Instant::now();
        board.post("no states".into(), true);
        board.post("Saved Slot 1".into(), false);
        board.post("Saved Slot 1".into(), false);
        board.post("no undo".into(), true);
        for (millis, expected) in [
            (0, Some(("no states", true))),
            (4_999, Some(("no states", true))),
            (5_000, Some(("Saved Slot 1", false))),
            (6_999, Some(("Saved Slot 1", false))),
            (7_000, Some(("no undo", true))),
            (11_999, Some(("no undo", true))),
            (12_000, None),
        ] {
            let shown = shown_at(&mut toasts, &board, start + Duration::from_millis(millis));
            let expected = expected.map(|(text, failed)| (text.to_owned(), failed));
            assert_eq!(shown, expected, "at {millis} ms");
        }
    }

    #[test]
    fn a_warning_behind_the_settings_is_not_on_screen() {
        let mut dock = CouchDock::new(None);
        dock.warnings.insert(Warning::PakRescued, "a copy".into());
        dock.set_suspended(false);
        assert_eq!(dock.warnings().len(), 1);
        dock.set_suspended(true);
        assert!(dock.warnings().is_empty());
    }

    #[test]
    fn a_warning_stays_until_its_cause_is_gone() {
        let board = SaveStateBoard::default();
        let mut toasts = Toasts::default();
        let start = Instant::now();
        let mut shown = |secs| {
            let notice = shown_at(&mut toasts, &board, start + Duration::from_secs(secs));
            (
                standing_warning(&board.snapshot()),
                notice.map(|(text, _)| text),
            )
        };
        let warning = Some("not saving".to_owned());

        board.warn(Warning::PakNotSaving, "not saving");
        board.post("Saved Slot 1".into(), false);
        assert_eq!(shown(0), (warning.clone(), Some("Saved Slot 1".to_owned())));
        assert_eq!(shown(2), (warning.clone(), None));
        assert_eq!(shown(3_600), (warning.clone(), None));
        // Losing save states says nothing about the warning's cause.
        board.set_unavailable("no states");
        assert_eq!(shown(3_601), (warning.clone(), None));

        // Causes end one by one, and the worst is read first.
        board.warn(Warning::CartridgeNotSaving, "no save file");
        board.warn(Warning::PakNotSaving, "not saving");
        assert_eq!(
            shown(3_602),
            (Some("not saving\nno save file".to_owned()), None)
        );
        assert!(board.clear_warning(Warning::CartridgeNotSaving));
        assert!(!board.clear_warning(Warning::CartridgeNotSaving));
        assert_eq!(shown(3_603), (warning, None));
        assert!(board.clear_warning(Warning::PakNotSaving));
        assert_eq!(shown(3_604), (None, None));
    }

    #[test]
    fn suspension_releases_push_to_talk_over_room_link_without_a_redraw() {
        use std::io::{BufRead, BufReader};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let link =
            RoomLinkClient::connect(listener.local_addr().unwrap(), &[1; 16], || {}).unwrap();
        let (app, _) = listener.accept().unwrap();
        let mut dock = CouchDock::new(Some(link));
        assert!(dock.toggle_quick_drawer());
        assert!(dock.sync_gamepad_ptt(true, true));
        assert!(dock.send_to_room(&CouchCommand::SetPushToTalk(true)));
        app.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut lines = BufReader::new(app).lines().skip(1);
        let mut expect_hold = |held| {
            let command = lines.next().unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<fn64_net::room::RoomCommand>(&command).unwrap(),
                room_command(&CouchCommand::SetPushToTalk(held)).unwrap()
            );
        };
        expect_hold(true);
        dock.set_suspended(true);
        expect_hold(false);
        dock.set_suspended(true);
        dock.set_suspended(false);
        assert!(!dock.sync_gamepad_ptt(true, true));
        assert!(!dock.sync_gamepad_ptt(false, true));
        assert!(dock.sync_gamepad_ptt(true, true));
        drop(dock);
        assert!(lines.next().is_none());
    }

    #[test]
    fn focus_loss_clears_push_to_talk_even_while_suspended() {
        for suspended in [false, true] {
            let mut dock = CouchDock::new(None);
            assert!(dock.toggle_quick_drawer());
            dock.set_suspended(suspended);
            assert!(dock.ui.sync_gamepad_ptt(true));
            assert!(!dock.on_window_event(&winit::event::WindowEvent::Focused(false), 1.0));
            assert!(!dock.ui.sync_gamepad_ptt(false), "held after focus loss");
            assert!(!dock.sync_gamepad_ptt(true, false));
            dock.set_suspended(false);
            assert!(!dock.sync_gamepad_ptt(true, true));
            assert!(!dock.sync_gamepad_ptt(false, true));
            assert!(dock.sync_gamepad_ptt(true, true));
        }
    }

    #[test]
    fn the_drawer_follows_the_room_and_sends_it_the_players_commands() {
        use std::io::{BufRead as _, BufReader, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let link = RoomLinkClient::connect(address, &[1; 16], || {}).unwrap();
        let (mut app, _) = listener.accept().unwrap();
        let mut dock = CouchDock::new(Some(link));
        assert_eq!(dock.invite(), None);

        let view = crate::room_ui::tests::sample_view();
        let mut line = serde_json::to_vec(&view).unwrap();
        line.push(b'\n');
        app.write_all(&line).unwrap();
        let until_changed = |dock: &mut CouchDock| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !dock.take_room_change() {
                assert!(Instant::now() < deadline, "the room never changed");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        until_changed(&mut dock);
        assert!(!dock.take_room_change());
        assert_eq!(dock.invite(), Some(view.invite));

        assert!(dock.send_to_room(&CouchCommand::SendChat("gg".into())));
        assert!(!dock.send_to_room(&CouchCommand::SetVsync(true)));
        let mut lines = BufReader::new(app.try_clone().unwrap()).lines();
        assert_eq!(lines.next().unwrap().unwrap(), "01".repeat(16));
        assert_eq!(lines.next().unwrap().unwrap(), r#"{"chat":"gg"}"#);

        drop(lines);
        app.shutdown(std::net::Shutdown::Both).unwrap();
        until_changed(&mut dock);
        assert!(!dock.in_room());
        assert!(!dock.send_to_room(&CouchCommand::SendChat("gg".into())));
    }

    #[test]
    fn auto_crop_follows_seats_and_leaves_spectators_uncropped() {
        use fn64_render_wgpu::SoloScreenCrop::*;
        assert_eq!(crop_for_seat(Some(0), 2), Split2pTop);
        assert_eq!(crop_for_seat(Some(1), 2), Split2pBottom);
        for (seat, mode) in [QuadP1, QuadP2, QuadP3, QuadP4].into_iter().enumerate() {
            assert_eq!(crop_for_seat(Some(seat), 4), mode);
        }
        assert_eq!(crop_for_seat(None, 4), Off);
        assert_eq!(crop_for_seat(Some(0), 1), Off);
    }

    #[test]
    fn additive_commands_classify_to_expected_host_subsystems() {
        use fn64_ui::couch::{ControllerPreset, HudUpscaleMode};
        use fn64_ui::N64Button;

        let mut dock = CouchDock::new(None);
        for cmd in [
            CouchCommand::CompleteFtue,
            CouchCommand::SkipFtue,
            CouchCommand::OpenJoinModal,
            CouchCommand::CloseJoinModal,
            CouchCommand::ConfirmCustomRelay("wss://custom.example".into()),
        ] {
            assert_eq!(dock.route_additive_command(&cmd), Some(CommandRoute::RoomUi));
        }
        for cmd in [
            CouchCommand::SelectControllerPreset(ControllerPreset::ClassicSixButton),
            CouchCommand::BeginButtonRemap(N64Button::A),
            CouchCommand::CancelButtonRemap,
            CouchCommand::BeginStickCalibration,
            CouchCommand::ResetStickCalibration,
            CouchCommand::SetStickDeadzonePercent(12),
            CouchCommand::SetRumbleEnabled(true),
        ] {
            assert_eq!(
                dock.route_additive_command(&cmd),
                Some(CommandRoute::InputPresets)
            );
        }
        for cmd in [
            CouchCommand::SetAutoSaveEnabled(true),
            CouchCommand::LoadAutoSave,
        ] {
            assert_eq!(
                dock.route_additive_command(&cmd),
                Some(CommandRoute::SaveStates)
            );
        }
        assert_eq!(
            dock.route_additive_command(&CouchCommand::CaptureScreenshot),
            Some(CommandRoute::Screenshot)
        );
        for cmd in [
            CouchCommand::SetAnisotropic16x(true),
            CouchCommand::SetDeband32Bit(true),
            CouchCommand::SetFloatPrecision(true),
            CouchCommand::SetRemasterLighting(false),
            CouchCommand::SetHudSpriteUpscale(HudUpscaleMode::Smart2D),
        ] {
            assert_eq!(
                dock.route_additive_command(&cmd),
                Some(CommandRoute::VideoConfig)
            );
        }
        assert_eq!(dock.route_additive_command(&CouchCommand::SetVsync(true)), None);
    }

    #[test]
    fn drawer_visuals_use_field_aspect_and_fixed_fifo() {
        let mut video = VideoConfig {
            zoom_fill: true,
            frame_rate_override: Some(crate::video_config::FrameRateTarget::Hz120),
            ..Default::default()
        };
        let state = visuals(
            &video,
            Some((320, 240)),
            false,
            NegotiatedPresentMode::Fifo,
            &[NegotiatedPresentMode::Fifo],
        );
        assert_eq!(state.aspect, GameAspect::Fill);
        assert_eq!(state.camera, None);
        assert!(state.vsync && state.vsync_locked.unwrap().contains("FIFO"));
        assert_eq!(
            motion_label(&video),
            "120 Hz target / native motion"
        );
        video.field_camera = crate::video_config::CameraAspect::Ultrawide;
        assert_eq!(
            visuals(
                &video,
                None,
                false,
                NegotiatedPresentMode::Fifo,
                &[NegotiatedPresentMode::Fifo]
            )
            .camera,
            Some("21:9 camera active")
        );
        video.field_camera = crate::video_config::CameraAspect::Widescreen;
        assert_eq!(
            visuals(
                &video,
                None,
                false,
                NegotiatedPresentMode::Fifo,
                &[NegotiatedPresentMode::Fifo]
            )
            .camera,
            Some("16:9 camera active")
        );
    }

    #[test]
    fn every_drawer_filter_reads_back_as_chosen() {
        let mut video = VideoConfig::default();
        for filter in [
            ViewFilter::CrtScanlines,
            ViewFilter::ApertureGrille,
            ViewFilter::StudioMonitorCrt,
            ViewFilter::N64Blur,
            ViewFilter::Clean,
        ] {
            apply_filter(&mut video, filter);
            assert_eq!(
                visuals(
                    &video,
                    None,
                    false,
                    NegotiatedPresentMode::Fifo,
                    &[NegotiatedPresentMode::Fifo]
                )
                .filter,
                filter
            );
        }
    }

    #[test]
    fn closed_drawer_does_zero_preview_work_and_open_saves_tab_caps_at_2_hz() {
        let mut dock = CouchDock::new(None);
        let frame = vec![0x90; 4 * 4 * 4];
        let start = Instant::now();
        let mut capture_calls = 0u64;

        // Drawer open on default Couch tab -> Saves tab is not visible -> 0 work.
        assert!(!dock.wants_live_preview());
        for seq in 1..=30u64 {
            assert!(!dock.sample_preview(start + Duration::from_millis(seq * 16), seq, || {
                capture_calls += 1;
                Some((4, 4, Cow::Borrowed(&frame)))
            }));
        }
        assert_eq!(capture_calls, 0);
        assert_eq!(dock.preview_sample_count(), 0);

        // Select Saves tab, then close drawer -> strictly 0 work.
        dock.select_drawer_tab(DrawerTab::Saves);
        dock.set_drawer_open(false);
        assert!(!dock.wants_live_preview());
        for seq in 31..=120u64 {
            assert!(!dock.sample_preview(start + Duration::from_millis(seq * 16), seq, || {
                capture_calls += 1;
                Some((4, 4, Cow::Borrowed(&frame)))
            }));
        }
        assert_eq!(capture_calls, 0);
        assert_eq!(dock.preview_sample_count(), 0);

        // Reopen rail on Saves sub-panel -> samples at most 2 Hz.
        dock.open_saves_tab();
        assert!(dock.wants_live_preview());
        for i in 0..90u64 {
            let t = start + Duration::from_secs(10) + Duration::from_millis(i * 16);
            dock.sample_preview(t, 200 + i, || {
                capture_calls += 1;
                Some((4, 4, Cow::Borrowed(&frame)))
            });
        }
        // 90 * 16ms = 1424ms -> t=0, 500ms, 1000ms => 3 samples.
        assert_eq!(capture_calls, 3);
        assert_eq!(dock.preview_sample_count(), 3);

        // Suspending the drawer (settings overlay open) stops preview work too.
        dock.set_suspended(true);
        assert!(!dock.wants_live_preview());
        assert!(!dock.sample_preview(start + Duration::from_secs(20), 999, || {
            capture_calls += 1;
            Some((4, 4, Cow::Borrowed(&frame)))
        }));
        assert_eq!(capture_calls, 3);
    }

    #[test]
    fn live_stats_throttle_caps_at_4_hz_skips_hidden_drawer_and_tracks_scale_fallback() {
        let mut throttle = LiveStatsThrottle::default();
        let t0 = Instant::now();
        let sample60 = HudSample {
            fps: 60.0,
            interval_p50_ms: 16.7,
            pump_p50_ms: 4.1,
            pump_p95_ms: 6.2,
            pump_max_ms: 9.0,
            samples: 60,
        };
        let sample30 = HudSample {
            fps: 30.0,
            interval_p50_ms: 33.3,
            pump_p50_ms: 12.0,
            pump_p95_ms: 15.0,
            pump_max_ms: 20.0,
            samples: 60,
        };

        // Hidden drawer does zero publication work.
        let _ = throttle.sample(
            false,
            t0,
            LiveStatsInput {
                present_fps: Some(60.0),
                timing: Some(sample60),
                requested_scale: 4,
                actual_scale: 4,
                ..Default::default()
            },
        );
        assert_eq!(throttle.publishes, 0);

        // First visible frame publishes immediately.
        let first = throttle.sample(
            true,
            t0,
            LiveStatsInput {
                present_fps: Some(60.0),
                timing: Some(sample60),
                requested_scale: 4,
                actual_scale: 4,
                ..Default::default()
            },
        );
        assert_eq!(throttle.publishes, 1);
        assert_eq!(first.present_fps, Some(60.0));
        assert_eq!(first.vi_fps, Some(60.0));
        assert_eq!(first.frame_time_ms, Some(16.7));
        assert_eq!(first.requested_scale, 4);
        assert_eq!(first.actual_scale, 4);
        assert_eq!(first.scale_fallback_reason, None);

        // Mid-interval frames (< 250 ms) keep the latched readout (zero churn).
        let mid = throttle.sample(
            true,
            t0 + Duration::from_millis(120),
            LiveStatsInput {
                present_fps: Some(30.0),
                timing: Some(sample30),
                requested_scale: 4,
                actual_scale: 1,
                scale_fallback: Some(ScaleFallbackReason::Unavailable(
                    fn64_render::PresentationGeometryUnavailable::UnsupportedTask,
                )),
                ..Default::default()
            },
        );
        assert_eq!(throttle.publishes, 1);
        assert_eq!(mid, first);

        // At 250 ms (4 Hz), the fallback reason and updated timing publish.
        let refreshed = throttle.sample(
            true,
            t0 + STATS_REFRESH,
            LiveStatsInput {
                present_fps: Some(30.0),
                timing: Some(sample30),
                requested_scale: 4,
                actual_scale: 1,
                scale_fallback: Some(ScaleFallbackReason::Unavailable(
                    fn64_render::PresentationGeometryUnavailable::UnsupportedTask,
                )),
                ..Default::default()
            },
        );
        assert_eq!(throttle.publishes, 2);
        assert_eq!(refreshed.present_fps, Some(30.0));
        assert_eq!(refreshed.vi_fps, Some(30.0));
        assert_eq!(refreshed.frame_time_ms, Some(33.3));
        assert_eq!(refreshed.requested_scale, 4);
        assert_eq!(refreshed.actual_scale, 1);
        assert_eq!(refreshed.scale_fallback_reason, Some("unsupported scene"));

        // Changing requested scale reflects immediately without waiting 250 ms.
        let rescaled = throttle.sample(
            true,
            t0 + STATS_REFRESH + Duration::from_millis(16),
            LiveStatsInput {
                present_fps: Some(30.0),
                timing: Some(sample30),
                requested_scale: 1,
                actual_scale: 1,
                scale_fallback: Some(ScaleFallbackReason::Priming),
                ..Default::default()
            },
        );
        assert_eq!(throttle.publishes, 3);
        assert_eq!(rescaled.requested_scale, 1);
        assert_eq!(rescaled.actual_scale, 1);
        assert_eq!(rescaled.scale_fallback_reason, None);
    }

    #[test]
    fn underrun_delta_tracker_resets_cleanly_on_latency_preset_switch() {
        let mut tracker = UnderrunDeltaTracker::default();
        assert_eq!(tracker.observe(LatencyPreset::Safe, None), None);
        assert_eq!(tracker.observe(LatencyPreset::Safe, Some(10)), Some(0));
        assert_eq!(tracker.observe(LatencyPreset::Safe, Some(13)), Some(3));
        // Switching to Low starts a fresh +0 delta from the current counter.
        assert_eq!(tracker.observe(LatencyPreset::Low, Some(13)), Some(0));
        assert_eq!(tracker.observe(LatencyPreset::Low, Some(15)), Some(2));
        // Switching back to Safe resets cleanly again.
        assert_eq!(tracker.observe(LatencyPreset::Safe, Some(15)), Some(0));
    }

    fn synthetic_scene_thumb(hue: u8) -> Thumbnail {
        let mut rgba = vec![0u8; crate::save_preview::THUMBNAIL_RGBA_LEN];
        for y in 0..crate::save_preview::THUMBNAIL_HEIGHT {
            for x in 0..crate::save_preview::THUMBNAIL_WIDTH {
                let idx = ((y * crate::save_preview::THUMBNAIL_WIDTH + x) * 4) as usize;
                let sky = y < 68;
                let (r, g, b) = if sky {
                    (
                        hue.wrapping_add((x / 3) as u8),
                        (40 + y * 2).min(220) as u8,
                        (120 + y).min(240) as u8,
                    )
                } else {
                    let stripe = ((x / 12 + y / 12) % 2) as u8 * 24;
                    (
                        34u8.saturating_add(stripe),
                        (100u8.saturating_add(hue / 3)).saturating_add(stripe),
                        48u8.saturating_add(stripe),
                    )
                };
                rgba[idx..idx + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
        Thumbnail::from_rgba(rgba).expect("valid 160x120 thumbnail")
    }

    fn render_drawer_frame(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        snapshot: crate::save_states::BoardSnapshot,
    ) -> (u32, u32, Vec<u8>) {
        let (width, height) = (1600u32, 900u32);
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("save-cards-drawer-test"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());

        let board = SaveStateBoard::default();
        board.set_test_snapshot(snapshot);

        let mut dock = CouchDock::new(None);
        dock.select_drawer_tab(DrawerTab::Saves);
        let live_thumb = synthetic_scene_thumb(95);
        dock.sample_preview(Instant::now(), 1, || {
            Some((
                live_thumb.width(),
                live_thumb.height(),
                Cow::Borrowed(live_thumb.rgba()),
            ))
        });

        let video = VideoConfig::default();
        let host = DockHost {
            game_title: Some("Test Game"),
            video: &video,
            presets: &Default::default(),
            textures: None,
            port_mask: 0x01,
            save_chip: Some("EEPROM 4K"),
            engine: EngineMode::InstantPlay,
            native: NativeStatus::InstantReady,
            native_elapsed: None,
            native_unavailable_note: None,
            automatic_native: None,
            in_match: false,
            save_states: &board,
            state_slot: StateSlot::One,
            save_bindings: SaveStateBindings {
                save_key: Some("F5"),
                load_key: Some("F9"),
                note: None,
            },
            timing_sample: None,
            actual_scale: 1,
            scale_fallback: None,
            predicted_raster: Some((320, 240)),
            auto_scale_capped: false,
            hd_coverage: None,
            latency_preset: LatencyPreset::Safe,
            game_audio: Some(fn64_ui::couch::GameAudio {
                volume_percent: 100,
                muted: false,
            }),
            audio_underrun_events: Some(0),
            negotiated_present_mode: NegotiatedPresentMode::Fifo,
            max_frame_latency: 2,
            supported_present_modes: &[NegotiatedPresentMode::Fifo],
            controls: None,
            accessories: None,
            smooth_motion: None,
            enhancements: None,
            controller_studio: None,
            auto_save_enabled: false,
            auto_save_card: None,
            auto_save_unloadable_reason: None,
            save_chip_choice: None,
            save_chip_restart_required: false,
            offline_cheats: None,
            glyph_set: InputGlyphSet::default(),
            graphics_backend: Some("Metal"),
            standalone_mode: false,
            quick_chat_key_label: Some("/"),
            diagnostics: Default::default(),
        };

        // Run two frames so egui finishes layout measurement and texture uploads.
        for _ in 0..2 {
            let _ = dock.run(device, queue, format, (width, height), 1.0, &host);
            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("clear"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.04,
                                g: 0.05,
                                b: 0.08,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    occlusion_query_set: None,
                    timestamp_writes: None,
                    multiview_mask: None,
                });
            }
            dock.encode(device, queue, &mut encoder, &view);
            queue.submit(std::iter::once(encoder.finish()));
            dock.finish();
        }

        let rgba = crate::present::read_texture_rgba8(device, queue, &target, width, height)
            .expect("readback rendered drawer");
        let non_bg = (0..height as usize)
            .flat_map(|y| (1200..width as usize).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let i = (y * width as usize + x) * 4;
                rgba[i] > 35 || rgba[i + 1] > 35 || rgba[i + 2] > 45
            })
            .count();
        assert!(non_bg > 10_000, "drawer rendered too few visible pixels: {non_bg}");
        (width, height, rgba)
    }

    /// Headless wgpu render of the Couch Drawer's Saves tab in both idle and
    /// loading states. Set `SAVE_CARDS_PNG_OUT` (idle) and/or
    /// `SAVE_CARDS_LOADING_PNG_OUT` (loading) to write PNGs for visual inspection.
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn render_saves_drawer_to_png() {
        use crate::save_states::{BoardSlot, BoardUndoBanner, PendingSlotOp};

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = crate::present::pollster_block_on(instance.request_adapter(&Default::default()))
            .expect("host graphics adapter");
        let (device, queue) =
            crate::present::pollster_block_on(adapter.request_device(&Default::default()))
                .expect("host graphics device");

        let now = SystemTime::now();
        let thumb1 = synthetic_scene_thumb(40);
        let thumb3 = synthetic_scene_thumb(140);

        // 1. Idle state: occupied loadable (active), empty, unloadable, and Undo/Redo row.
        let idle_snapshot = crate::save_states::BoardSnapshot {
            warnings: Default::default(),
            availability: BoardAvailability::Available,
            slots: [
                Some(BoardSlot {
                    saved_at: now - Duration::from_secs(180),
                    play_time_secs: Some(750),
                    thumbnail: Some(thumb1.clone()),
                    loadable: true,
                    unloadable_reason: None,
                }),
                None,
                Some(BoardSlot {
                    saved_at: now - Duration::from_secs(90_000),
                    play_time_secs: None,
                    thumbnail: None,
                    loadable: false,
                    unloadable_reason: Some(fn64_ui::couch::UnloadableReason::OlderVersion),
                }),
                Some(BoardSlot {
                    saved_at: now - Duration::from_secs(3600),
                    play_time_secs: Some(3660),
                    thumbnail: Some(thumb3.clone()),
                    loadable: true,
                    unloadable_reason: None,
                }),
            ],
            pending_slot: None,
            undo_banner: Some(BoardUndoBanner {
                label: "Undid load".to_owned(),
                can_undo: true,
                can_redo: true,
                busy: false,
            }),
            undo_depth: 2,
            redo_depth: 1,
            history_note: None,
            live_play_time_secs: Some(845),
        };
        let (w, h, idle_rgba) = render_drawer_frame(&device, &queue, idle_snapshot);
        if let Ok(path) = std::env::var("SAVE_CARDS_PNG_OUT") {
            fn64_render_reference::png_dump::write_png(std::path::Path::new(&path), w, h, &idle_rgba)
                .expect("write idle drawer PNG");
        }

        // 2. Loading state: Slot 3 is loading while Slot 1 is occupied and Slot 2 is empty.
        let loading_snapshot = crate::save_states::BoardSnapshot {
            warnings: Default::default(),
            availability: BoardAvailability::Available,
            slots: [
                Some(BoardSlot {
                    saved_at: now - Duration::from_secs(180),
                    play_time_secs: Some(750),
                    thumbnail: Some(thumb1),
                    loadable: true,
                    unloadable_reason: None,
                }),
                None,
                Some(BoardSlot {
                    saved_at: now - Duration::from_secs(3600),
                    play_time_secs: Some(3660),
                    thumbnail: Some(thumb3),
                    loadable: true,
                    unloadable_reason: None,
                }),
                None,
            ],
            pending_slot: Some((StateSlot::Three, PendingSlotOp::Loading)),
            undo_banner: Some(BoardUndoBanner {
                label: "Before your last load".to_owned(),
                can_undo: true,
                can_redo: false,
                busy: true,
            }),
            undo_depth: 1,
            redo_depth: 0,
            history_note: None,
            live_play_time_secs: Some(845),
        };
        let (w, h, loading_rgba) = render_drawer_frame(&device, &queue, loading_snapshot);
        if let Ok(path) = std::env::var("SAVE_CARDS_LOADING_PNG_OUT") {
            fn64_render_reference::png_dump::write_png(
                std::path::Path::new(&path),
                w,
                h,
                &loading_rgba,
            )
            .expect("write loading drawer PNG");
        }
    }

    fn proof_dir_from_env() -> Option<std::path::PathBuf> {
        std::env::var_os("FN64_UI_PROOF_DIR").map(std::path::PathBuf::from)
    }

    /// Headless wgpu visual proof rendering real compiled `CouchUi` views
    /// (Home Library, Floating `F1` Quick Drawer, `F1` + `Tab` Coexistence,
    /// the profile editor, first run and the online room) to PNG files.
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn render_couch_ui_proof_pngs() {
        use fn64_ui::couch::{
            AccessoriesState, ControlsState, CouchGame, CouchHomeSnapshot, HomeTab, LaunchRoute,
            LinkQuality, LocalTextures, MemberGame, P1AccessoryChoice, PortAccessoryStatus,
            PortHapticCapability, RoomInfo, RoomMember, RoomPhase,
        };

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = crate::present::pollster_block_on(instance.request_adapter(&Default::default()))
            .expect("host graphics adapter");
        let (device, queue) =
            crate::present::pollster_block_on(adapter.request_device(&Default::default()))
                .expect("host graphics device");

        let (width, height) = (1920u32, 1080u32);
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let out_dir = proof_dir_from_env();
        if let Some(dir) = &out_dir {
            std::fs::create_dir_all(dir).expect("create proof dir");
        }

        let make_target = |label: &str| {
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            (tex, view)
        };

        let save_png = |name: &str, rgba: &[u8]| {
            if let Some(dir) = &out_dir {
                let path = std::path::Path::new(dir).join(name);
                fn64_render_reference::png_dump::write_png(&path, width, height, rgba)
                    .expect("write desktop proof PNG");
            }
        };

        // Synthetic alpine-racing backdrop painted behind the in-game drawer proofs so
        // the drawer’s `rgba(10,11,15,0.92)` translucency is directly visible.
        let mut game_backdrop = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            let fy = y as f32 / height as f32;
            for x in 0..width {
                let fx = x as f32 / width as f32;
                let idx = ((y * width + x) * 4) as usize;
                let (r, g, b) = if fy < 0.56 {
                    // Alpine dusk sky gradient with bright sun glow.
                    let dx = (fx - 0.27) * 1.77;
                    let dy = fy - 0.30;
                    let sun = (-(dx * dx + dy * dy) * 32.0).exp();
                    let r = (36.0 + fy * 110.0 + sun * 220.0).min(255.0) as u8;
                    let g = (72.0 + fy * 105.0 + sun * 195.0).min(255.0) as u8;
                    let b = (138.0 + fy * 70.0 + sun * 130.0).min(255.0) as u8;
                    (r, g, b)
                } else {
                    // Emerald hills + centered dark racing track with red/white curbs.
                    let road_half = 0.04 + (fy - 0.56) * 0.62;
                    let dist = (fx - 0.40).abs();
                    if dist < road_half * 0.88 {
                        let center_line = dist < 0.004 && ((y / 28) % 2 == 0);
                        if center_line {
                            (236, 198, 102)
                        } else {
                            (44, 48, 58)
                        }
                    } else if dist < road_half {
                        if ((y / 22) % 2) == 0 {
                            (210, 62, 54)
                        } else {
                            (236, 238, 244)
                        }
                    } else {
                        let band = ((y / 24) % 2) as u8 * 10;
                        (44 + band, 102 + band, 64 + band)
                    }
                };
                game_backdrop[idx..idx + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }

        let games = [
            CouchGame {
                id: "alpenglow",
                title: "Alpenglow GP",
                raw_title: None,
                genre: Some("Racing"),
                year: None,
                developer: None,
                players: None,
                summary: None,
                detail: Some("Alpine Circuit / USA / EEPROM 16K / Last played 14 min ago"),
                disambiguator: None,
                content_hash: "alpenglow-gp-seed-2",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: true,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: true,
                duplicate_count: 0,
                custom_cover: None,
                has_custom_cover: false,
            },
            CouchGame {
                id: "aether",
                title: "Aether Drift",
                raw_title: None,
                genre: Some("Racing"),
                year: None,
                developer: None,
                players: None,
                summary: None,
                detail: Some("Orbital Vector / USA / SRAM"),
                disambiguator: None,
                content_hash: "aether-drift-seed-1",
                native: NativeStatus::Compiling,
                native_elapsed: Some(Duration::from_secs(12)),
                recent: true,
                available: true,
                launch_route: LaunchRoute::BuildingAndWait,
                favorite: false,
                duplicate_count: 0,
                custom_cover: None,
                has_custom_cover: false,
            },
            CouchGame {
                id: "cinder",
                title: "Cinder Vale",
                raw_title: None,
                genre: Some("Action"),
                year: None,
                developer: None,
                players: None,
                summary: None,
                detail: Some("Volcanic Keep / USA / FlashRAM"),
                disambiguator: None,
                content_hash: "cinder-vale-seed-3",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: true,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: false,
                duplicate_count: 0,
                custom_cover: None,
                has_custom_cover: false,
            },
            CouchGame {
                id: "vespera",
                title: "Vespera Circuit",
                raw_title: None,
                genre: Some("Sports"),
                year: None,
                developer: None,
                players: None,
                summary: None,
                detail: Some("Coastal Stage / JPN / EEPROM 4K"),
                disambiguator: None,
                content_hash: "vespera-circuit-seed-0",
                native: NativeStatus::InstantReady,
                native_elapsed: None,
                recent: false,
                available: true,
                launch_route: LaunchRoute::Dynamic {
                    reason: "Instant Play ready",
                    background_note: None,
                },
                favorite: false,
                duplicate_count: 0,
                custom_cover: None,
                has_custom_cover: false,
            },
            CouchGame {
                id: "kestrel",
                title: "Kestrel Spire",
                raw_title: None,
                genre: Some("Puzzle"),
                year: None,
                developer: None,
                players: None,
                summary: None,
                detail: Some("Skyline Run / USA / Controller Pak"),
                disambiguator: None,
                content_hash: "kestrel-spire-seed-4",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: false,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: false,
                duplicate_count: 0,
                custom_cover: None,
                has_custom_cover: false,
            },
            CouchGame {
                id: "boreal",
                title: "Boreal Harbor",
                raw_title: None,
                genre: Some("Adventure"),
                year: None,
                developer: None,
                players: None,
                summary: None,
                detail: Some("Northern Fjord / EUR / EEPROM 4K"),
                disambiguator: None,
                content_hash: "boreal-harbor-seed-5",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: false,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: false,
                duplicate_count: 0,
                custom_cover: None,
                has_custom_cover: false,
            },
        ];

        let home_ports = [
            CouchPort {
                occupant: PortOccupant::Local,
                name: "Jeremy",
                ready: true,
                speaking: false,
                ping_ms: None,
            },
            CouchPort::default(),
            CouchPort::default(),
            CouchPort::default(),
        ];

        {
            use fn64_ui::couch::profile_picker::{Accent, BuiltInAvatar, ProfileAvatar, UserProfile};
            let players = [
                (
                    "default",
                    "Jeremy",
                    BuiltInAvatar::ControllerPort,
                    Accent::Gold,
                ),
                ("other", "Alex", BuiltInAvatar::Fox, Accent::Cobalt),
            ]
            .map(|(id, name, icon, accent)| UserProfile {
                id: id.into(),
                name: name.into(),
                avatar: ProfileAvatar::BuiltIn { icon },
                accent,
                created_at_epoch_s: 0,
            });
            let mut ui = CouchUi::new();
            let mut snap = CouchHomeSnapshot {
                games: &games,
                profiles: &players,
                active_player: Some("default"),
                ports: home_ports,
                controller: Some("Wireless Controller"),
                auto_fetch_art: true,
                ..CouchHomeSnapshot::default()
            };
            let (tex, view) = make_target("proof-home");
            for name in [
                "01-home-library.png",
                "04-profile.png",
                "05-first-run.png",
                "06-play-online.png",
                "07-boot.png",
            ] {
                if name == "05-first-run.png" {
                    ui = CouchUi::new();
                    snap.games = &[];
                    snap.ftue = Some(fn64_ui::couch::FtueState {
                        visible: true,
                        auto_fetch_art: true,
                        ..Default::default()
                    });
                }
                if name == "06-play-online.png" {
                    ui = CouchUi::new();
                    ui.select_home_tab(HomeTab::Multiplayer);
                    ui.set_player_name("Jeremy");
                    snap.games = &games;
                    snap.ftue = None;
                    snap.relay_url = "wss://relay.fn64.app";
                }
                if name == "07-boot.png" {
                    ui = CouchUi::new();
                    snap.launch = Some(fn64_ui::couch::LaunchCard {
                        title: games[0].title,
                        stage: fn64_ui::couch::LaunchStage::Building {
                            step: NativeStatus::Compiling,
                            elapsed: Duration::from_secs(3),
                        },
                    });
                }
                let mut labels = Vec::new();
                for i in 0..4 {
                    let frame = ui.run_home((width, height), 1.0, &snap);
                    if i == 3 {
                        for shape in &frame.full_output.shapes {
                            if let egui::Shape::Text(text) = &shape.shape {
                                labels.push((
                                    text.galley.text().to_owned(),
                                    text.visual_bounding_rect().center(),
                                ));
                            }
                        }
                    }
                    let prepared = ui.prepare_gpu_frame(
                        &device,
                        &queue,
                        format,
                        frame.full_output,
                        (width, height),
                    );
                    let mut encoder = device.create_command_encoder(&Default::default());
                    ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                    queue.submit(std::iter::once(encoder.finish()));
                    ui.finish_gpu_frame(prepared);
                }
                let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                    .expect("readback home");
                save_png(name, &rgba);
                match name {
                    "01-home-library.png" => {
                        let pos = labels.iter().find(|(text, _)| text == "J").unwrap().1;
                        ui.push_event(egui::Event::PointerMoved(pos));
                        for pressed in [true, false] {
                            ui.push_event(egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            });
                        }
                    }
                    "04-profile.png" => {
                        assert!(labels.iter().any(|(label, _)| label == "Your Profile"))
                    }
                    "05-first-run.png" => assert!(labels.iter().any(|(label, _)| label == "Add Games Folder…")),
                    "06-play-online.png" => {
                        assert!(labels.iter().any(|(label, _)| label == "Play Online"));
                        assert!(!labels.iter().any(|(label, _)| label.contains("wss://")));
                    }
                    "07-boot.png" => assert!(labels.iter().any(|(label, _)| label == "Preparing your game…")),
                    _ => unreachable!(),
                }
            }
        }

        {
            let mut ui = CouchUi::new();
            let (tex, view) = make_target("proof-app-mark");
            let output = ui.context().run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width as f32, height as f32),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let rect = ui.max_rect();
                    ui.painter()
                        .rect_filled(rect, 0, fn64_ui::couch::SURFACE_ELEVATED);
                    fn64_ui::couch::paint_app_mark(
                        ui.painter(),
                        egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(720.0)),
                    );
                },
            );
            let prepared = ui.prepare_gpu_frame(&device, &queue, format, output, (width, height));
            let mut encoder = device.create_command_encoder(&Default::default());
            ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
            queue.submit(std::iter::once(encoder.finish()));
            ui.finish_gpu_frame(prepared);
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback app mark");
            save_png("00-controller-port.png", &rgba);
        }

        // 2. Active 4P Online Room (1920x1080)
        let members = [
            RoomMember {
                id: 0,
                name: "Jeremy",
                seat: Some(1),
                game: MemberGame::Ready,
                ping_ms: None,
                me: true,
                chat_muted: false,
                host: true,
                ready: true,
                region: None,
            },
            RoomMember {
                id: 1,
                name: "Elena",
                seat: Some(2),
                game: MemberGame::Ready,
                ping_ms: Some(18),
                me: false,
                chat_muted: false,
                host: false,
                ready: true,
                region: Some("US-East"),
            },
            RoomMember {
                id: 2,
                name: "Marcus",
                seat: Some(3),
                game: MemberGame::Ready,
                ping_ms: Some(24),
                me: false,
                chat_muted: false,
                host: false,
                ready: false,
                region: None,
            },
            RoomMember {
                id: 3,
                name: "Nadia",
                seat: None,
                game: MemberGame::Ready,
                ping_ms: Some(21),
                me: false,
                chat_muted: false,
                host: false,
                ready: false,
                region: None,
            },
        ];
        let room_chat = [
            ChatLine {
                author: "Elena",
                text: "All set - let's start on Alpine Pass first.",
                seat: Some(2),
                received_at_unix_secs: 1_700_000_000,
            },
            ChatLine {
                author: "Marcus",
                text: "Sounds good, ready whenever you launch.",
                seat: Some(3),
                received_at_unix_secs: 1_700_000_060,
            },
            ChatLine {
                author: "Nadia",
                text: "Watching round one while I grab my controller, then hopping in P4!",
                seat: None,
                received_at_unix_secs: 1_700_000_120,
            },
            ChatLine {
                author: "Jeremy",
                text: "Launching 3-player Grand Prix now - see you on the grid.",
                seat: Some(1),
                received_at_unix_secs: 1_700_000_180,
            },
        ];
        let room_info = RoomInfo {
            code: "K7M4P2",
            is_host: true,
            game: Some("Alpenglow GP"),
            members: &members,
            phase: RoomPhase::Lobby,
            start_block: None,
            link: Some(LinkQuality {
                delay_ms: 33,
                ping_ms: 24,
            }),
            notice: None,
            voice: None,
            ..RoomInfo::default()
        };
        {
            let mut ui = CouchUi::new();
            ui.select_home_tab(HomeTab::Multiplayer);
            let snap = CouchHomeSnapshot {
                games: &games,
                ports: home_ports,
                controller: Some("Wireless Controller"),
                room: Some(room_info),
                chat: &room_chat,
                ..CouchHomeSnapshot::default()
            };
            let (tex, view) = make_target("proof-room");
            for _ in 0..3 {
                let frame = ui.run_home((width, height), 1.0, &snap);
                let prepared =
                    ui.prepare_gpu_frame(&device, &queue, format, frame.full_output, (width, height));
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback room");
            save_png("03-online-room.png", &rgba);
        }

        // 3 & 4. Floating F1 Quick Drawer (solo) and F1 + Tab Coexistence (1920x1080)
        let thumb1 = synthetic_scene_thumb(40);
        let thumb2 = synthetic_scene_thumb(120);
        let thumb3 = synthetic_scene_thumb(200);
        let supported_modes = [PresentModeOption::Fifo, PresentModeOption::Mailbox];
        let game_snap = GameSnapshot {
            game_title: Some("Alpenglow GP"),
            game_audio: Some(fn64_ui::couch::GameAudio {
                volume_percent: 72,
                muted: false,
            }),
            enhancements: Some(EnhancementsState {
                widescreen: fn64_ui::couch::FeatureAvailability::Available,
                studio_monitor_crt_availability: fn64_ui::couch::FeatureAvailability::Available,
                ..Default::default()
            }),
            ports: [
                CouchPort {
                    occupant: PortOccupant::Local,
                    name: "Jeremy",
                    ready: true,
                    speaking: false,
                    ping_ms: None,
                },
                CouchPort {
                    occupant: PortOccupant::Remote,
                    name: "Elena",
                    ready: true,
                    speaking: false,
                    ping_ms: Some(18),
                },
                CouchPort {
                    occupant: PortOccupant::Remote,
                    name: "Marcus",
                    ready: true,
                    speaking: false,
                    ping_ms: Some(24),
                },
                CouchPort::default(),
            ],
            room: Some(RoomInfo {
                phase: RoomPhase::Playing,
                ..room_info
            }),
            chat: &room_chat,
            save_chip: Some("EEPROM 16K"),
            fps: Some(60.0),
            engine: EngineMode::LocalNativeAot,
            visuals: VisualsState {
                resolution: InternalResolution::Quadruple,
                aspect: GameAspect::Fill,
                filter: ViewFilter::Clean,
                vsync: true,
                ..Default::default()
            },
            latency: Some(LatencyState {
                preset: LatencyPresetChoice::Low,
                audio_target_ms: 24,
                audio_available: true,
                audio_underrun_delta: Some(0),
                negotiated_present_mode: "Mailbox",
                max_frame_latency: 2,
                selected_present_mode: PresentModeOption::Auto,
                supported_present_modes: &supported_modes,
            }),
            textures: Some(LocalTextures {
                folder: "/textures/alpenglow",
                default_folder: true,
                dumps: "/textures/alpenglow/dumps",
                overrides_enabled: true,
                indexed: Some(2),
                loaded_on_gpu: 2,
                ..Default::default()
            }),
            save_states: Some(SaveStates {
                availability: SaveStatesAvailability::Available,
                active: StateSlot::One,
                bindings: SaveStateBindings {
                    save_key: Some("F5"),
                    load_key: Some("F9"),
                    note: None,
                },
                cards: [
                    SlotCardState::Filled {
                        thumbnail: Some(thumb1.as_ui()),
                        relative_time: "2m ago",
                        absolute_time: "2026-12-28 13:40:00 UTC",
                        play_time: Some("01:14"),
                        loadable: true,
                    },
                    SlotCardState::Filled {
                        thumbnail: Some(thumb2.as_ui()),
                        relative_time: "18m ago",
                        absolute_time: "2026-12-28 13:24:00 UTC",
                        play_time: Some("00:48"),
                        loadable: true,
                    },
                    SlotCardState::Filled {
                        thumbnail: Some(thumb3.as_ui()),
                        relative_time: "Yesterday",
                        absolute_time: "2026-12-27 21:05:00 UTC",
                        play_time: None,
                        loadable: true,
                    },
                    SlotCardState::Empty,
                ],
                undo_banner: Some(UndoBanner {
                    label: "Loaded slot 1",
                    can_undo: true,
                    can_redo: false,
                    busy: false,
                }),
                undo_depth: 1,
                redo_depth: 0,
                ..SaveStates::default()
            }),
            controls: Some(ControlsState {
                per_game_profile: false,
                can_use_per_game: true,
                right_stick_threshold: 0.5,
                right_stick_hysteresis: 0.1,
                ..Default::default()
            }),
            accessories: Some(AccessoriesState {
                ports: [
                    PortAccessoryStatus {
                        port: 1,
                        device_name: Some("Wireless Controller"),
                        gamepad_connected: true,
                        guest_connected: true,
                        host_haptics: PortHapticCapability::Supported,
                        ..Default::default()
                    },
                    PortAccessoryStatus::default(),
                    PortAccessoryStatus::default(),
                    PortAccessoryStatus::default(),
                ],
                active_p1: P1AccessoryChoice::RumblePak,
                saved_p1: P1AccessoryChoice::RumblePak,
                ..Default::default()
            }),
            live_stats: Some(LiveStats {
                present_fps: Some(60.0),
                vi_fps: Some(60.0),
                frame_time_ms: Some(16.7),
                requested_scale: 4,
                actual_scale: 4,
                negotiated_present_mode: Some("Mailbox"),
                max_frame_latency: Some(2),
                latency_preset_label: Some("Low"),
                audio_underrun_delta: Some(0),
                ..Default::default()
            }),
            ..GameSnapshot::default()
        };

        for (file_name, docked_open) in [
            ("02-f1-quick-drawer.png", false),
            ("02b-f1-and-tab-coexistence.png", true),
        ] {
            let mut ui = CouchUi::new();
            ui.set_drawer_open(docked_open);
            ui.set_quick_drawer_open(true);
            // Let the 180 ms slide-in finish so the captured proof shows settled geometry.
            std::thread::sleep(Duration::from_millis(200));
            let (tex, view) = make_target(file_name);
            for _ in 0..3 {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &game_backdrop,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width * 4),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
                let frame = ui.run_game((width, height), 1.0, &game_snap);
                let prepared =
                    ui.prepare_gpu_frame(&device, &queue, format, frame.full_output, (width, height));
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback quick drawer");
            save_png(file_name, &rgba);
        }
    }

    /// Headless wgpu screenshot proof for Layer 1 Cinema Gallery Home Shell
    /// at Desktop `1280x760 (1.0x)` and Couch TV `1280x720 (1.5x = 853x480 logical)`.
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn render_layer1_home_shell_screenshots() {
        use fn64_ui::couch::profile_picker::{Accent, BuiltInAvatar, ProfileAvatar, UserProfile};
        use fn64_ui::couch::{
            CouchGame, CouchHomeSnapshot, InputGlyphSet, LaunchRoute, ThumbnailImage, UiScaleMode,
        };

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter =
            crate::present::pollster_block_on(instance.request_adapter(&Default::default()))
                .expect("host graphics adapter");
        let (device, queue) =
            crate::present::pollster_block_on(adapter.request_device(&Default::default()))
                .expect("host graphics device");
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;

        let out_dir = std::env::var_os("LAYER1_SCREENSHOT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("fn64-ux-layer1-screenshots"));
        std::fs::create_dir_all(&out_dir).expect("create layer1 screenshot dir");

        let covers_dir = std::env::var("LAYER1_COVERS_DIR").ok();
        let specs = [
            ("hamlet-kart", "Hamlet Kart", "Racing", NativeStatus::Ready, true, "hamlet-kart.png"),
            ("baja-challenge", "Baja Challenge", "Racing", NativeStatus::Ready, false, "baja-challenge.png"),
            ("driving-strikers", "Driving Strikers 64", "Sports", NativeStatus::InstantReady, false, "driving-strikers-64.png"),
            ("blobby64", "Blobby64", "Sports", NativeStatus::Ready, false, "blobby64.png"),
            ("blocks-flash", "Blocks Flash", "Puzzle", NativeStatus::Ready, false, "blocks-flash.png"),
            ("naval-combat", "Naval Combat Operations", "Action", NativeStatus::Compiling, false, "naval-combat-operations.png"),
            ("starlight-jp", "\u{661F}\u{7A7A}\u{30B0}\u{30E9}\u{30F3}\u{30D7}\u{30EA} 64", "Action", NativeStatus::Ready, false, "dead-ritual.png"),
            ("capture-flag", "Capture the Flag", "Action", NativeStatus::InstantReady, false, "capture-the-flag.png"),
        ];

        let decoded: Vec<Option<(u64, u32, u32, Vec<u8>)>> = specs
            .iter()
            .enumerate()
            .map(|(idx, (_, _, _, _, _, file))| {
                let dir = covers_dir.as_deref()?;
                let bytes = std::fs::read(std::path::Path::new(dir).join(file)).ok()?;
                let img = fn64_render_wgpu::texture_pack::decode_png_strict(&bytes).ok()?;
                Some(((idx as u64) + 100, img.width(), img.height(), img.rgba8().to_vec()))
            })
            .collect();

        let games: Vec<CouchGame<'_>> = specs
            .iter()
            .zip(&decoded)
            .map(|((id, title, genre, native, favorite, _), img)| {
                let custom_cover = img.as_ref().map(|(cid, w, h, rgba)| ThumbnailImage {
                    id: *cid,
                    width: *w,
                    height: *h,
                    rgba,
                });
                CouchGame {
                    id,
                    title,
                    raw_title: None,
                    genre: Some(genre),
                    year: None,
                    developer: None,
                    players: None,
                    summary: None,
                    detail: Some("Recently played"),
                    disambiguator: None,
                    content_hash: id,
                    native: *native,
                    native_elapsed: matches!(native, NativeStatus::Compiling)
                        .then_some(Duration::from_secs(14)),
                    recent: *favorite,
                    available: true,
                    launch_route: LaunchRoute::CachedNative,
                    favorite: *favorite,
                    duplicate_count: 0,
                    custom_cover,
                    has_custom_cover: img.is_some(),
                }
            })
            .collect();

        let players = [UserProfile {
            id: "default".into(),
            name: "Jeremy".into(),
            avatar: ProfileAvatar::BuiltIn {
                icon: BuiltInAvatar::ControllerPort,
            },
            accent: Accent::Gold,
            created_at_epoch_s: 0,
        }];

        let render_shot = |file_name: &str,
                           extent: (u32, u32),
                           scale_mode: UiScaleMode,
                           glyph_set: InputGlyphSet| {
            let (width, height) = extent;
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(file_name),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(scale_mode);
            let snap = CouchHomeSnapshot {
                games: &games,
                profiles: &players,
                active_player: Some("default"),
                glyph_set,
                auto_fetch_art: true,
                ..CouchHomeSnapshot::default()
            };
            for _ in 0..4 {
                let frame = ui.run_home(extent, 1.0, &snap);
                let prepared =
                    ui.prepare_gpu_frame(&device, &queue, format, frame.full_output, extent);
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback layer1 home shell");
            let path = std::path::Path::new(&out_dir).join(file_name);
            fn64_render_reference::png_dump::write_png(&path, width, height, &rgba)
                .expect("write layer1 screenshot PNG");
        };

        render_shot(
            "desktop-1280x760.png",
            (1280, 760),
            UiScaleMode::Compact,
            InputGlyphSet::KeyboardMouse,
        );
        render_shot(
            "couch-720p-1.5x.png",
            (1280, 720),
            UiScaleMode::Tv,
            InputGlyphSet::StandardAbxy,
        );
    }

    /// Headless wgpu screenshot proof for Layer 2 Overlaid 320px Right-Edge Esc
    /// Command Rail at Desktop `1280x760 (1.0x)` (Root + Display drill-in) and
    /// Couch TV `1280x720 (1.5x -> 853x480 logical)` (Root with gamepad tokens).
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn render_layer2_esc_rail_screenshots() {
        use fn64_ui::couch::{
            AccessoriesState, ControllerFamily, ControllerPreset, ControllerStudioState,
            ControlsState, GameAudio, InputGlyphSet, InternalResolution, LatencyPresetChoice,
            LatencyState, LivePadPreview, LiveStats, P1AccessoryChoice, PortAccessoryStatus,
            PortHapticCapability, PresentModeOption, SaveStateBindings, SaveStates,
            SaveStatesAvailability, SlotCardState, StateSlot, UiScaleMode, VisualsState,
            WidescreenMode,
        };

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter =
            crate::present::pollster_block_on(instance.request_adapter(&Default::default()))
                .expect("host graphics adapter");
        let backend_name = match adapter.get_info().backend {
            wgpu::Backend::Metal => "Metal",
            wgpu::Backend::Vulkan => "Vulkan",
            wgpu::Backend::Dx12 => "DX12",
            wgpu::Backend::Gl => "OpenGL",
            wgpu::Backend::BrowserWebGpu => "WebGPU",
            wgpu::Backend::Noop => "Noop",
        };
        let (device, queue) =
            crate::present::pollster_block_on(adapter.request_device(&Default::default()))
                .expect("host graphics device");
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;

        let out_dir = std::env::var_os("LAYER2_SCREENSHOT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("fn64-ux-layer2-screenshots"));
        std::fs::create_dir_all(&out_dir).expect("create layer2 screenshot dir");

        let make_game_backdrop = |width: u32, height: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (width * height * 4) as usize];
            let wf = width as f32;
            let hf = height as f32;
            for y in 0..height {
                let fy = y as f32 / hf;
                for x in 0..width {
                    let fx = x as f32 / wf;
                    let idx = ((y * width + x) * 4) as usize;
                    let (r, g, b) = if fy < 0.42 {
                        // Twilight sky gradient with warm horizon glow.
                        let t = fy / 0.42;
                        let glow = (1.0 - ((fx - 0.34).abs() * 2.4).min(1.0)).powi(2) * t;
                        let r = (14.0 + 36.0 * t + 110.0 * glow).min(255.0) as u8;
                        let g = (19.0 + 32.0 * t + 72.0 * glow).min(255.0) as u8;
                        let b = (42.0 + 48.0 * t + 28.0 * glow).min(255.0) as u8;
                        (r, g, b)
                    } else {
                        // Perspective racetrack extending full-bleed across the entire width.
                        let road_t = (fy - 0.42) / 0.58;
                        let center = 0.42;
                        let half_w = 0.05 + road_t * 0.28;
                        let dist = (fx - center).abs();
                        if dist < half_w {
                            let stripe = (dist < 0.008) && (((road_t * 14.0) as i32) % 2 == 0);
                            if stripe {
                                (206, 174, 62)
                            } else {
                                (36, 39, 49)
                            }
                        } else if dist < half_w + 0.018 {
                            let curb = ((road_t * 16.0) as i32) % 2 == 0;
                            if curb { (194, 46, 52) } else { (226, 228, 234) }
                        } else {
                            let band = ((road_t * 12.0) as i32) % 2 == 0;
                            if band { (24, 92, 46) } else { (20, 78, 39) }
                        }
                    };
                    buf[idx] = r;
                    buf[idx + 1] = g;
                    buf[idx + 2] = b;
                    buf[idx + 3] = 255;
                }
            }
            buf
        };

        let supported = [PresentModeOption::Fifo, PresentModeOption::Mailbox];
        let bindings: [(fn64_ui::N64Button, &str); 0] = [];

        let render_shot = |file_name: &str,
                           extent: (u32, u32),
                           scale_mode: UiScaleMode,
                           glyph_set: InputGlyphSet,
                           open_display: bool| {
            let (width, height) = extent;
            let backdrop = make_game_backdrop(width, height);
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(file_name),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(scale_mode);
            if open_display {
                ui.open_display_subview();
            } else {
                ui.set_quick_drawer_open(true);
            }
            std::thread::sleep(Duration::from_millis(160));
            let snap = GameSnapshot {
                game_title: Some("Hamlet Kart"),
                engine: EngineMode::LocalNativeAot,
                native: NativeStatus::Ready,
                fps: Some(60.0),
                glyph_set,
                game_audio: Some(GameAudio {
                    volume_percent: 80,
                    muted: false,
                }),
                visuals: VisualsState {
                    resolution: InternalResolution::Double,
                    predicted_raster: Some((1280, 960)),
                    aspect: GameAspect::Wide16x9,
                    filter: ViewFilter::Clean,
                    msaa: fn64_ui::MsaaMode::X4,
                    solo_screen_crop: fn64_ui::settings::SoloScreenCrop::Split2pTop,
                    ..Default::default()
                },
                enhancements: Some(EnhancementsState {
                    widescreen_mode: WidescreenMode::Wide16x9,
                    widescreen: fn64_ui::couch::FeatureAvailability::Available,
                    solo_screen_crop_availability: fn64_ui::couch::FeatureAvailability::Available,
                    studio_monitor_crt_availability: fn64_ui::couch::FeatureAvailability::Available,
                    anisotropic_16x_availability: fn64_ui::couch::FeatureAvailability::Available,
                    deband_32bit_availability: fn64_ui::couch::FeatureAvailability::Available,
                    float_precision_availability: fn64_ui::couch::FeatureAvailability::Available,
                    remaster_lighting_availability: fn64_ui::couch::FeatureAvailability::Available,
                    hud_upscale_availability: fn64_ui::couch::FeatureAvailability::Available,
                    smooth_motion_availability: fn64_ui::couch::FeatureAvailability::Available,
                    ..Default::default()
                }),
                latency: Some(LatencyState {
                    preset: LatencyPresetChoice::Low,
                    audio_target_ms: 40,
                    audio_available: true,
                    audio_underrun_delta: Some(0),
                    negotiated_present_mode: "Mailbox",
                    max_frame_latency: 2,
                    selected_present_mode: PresentModeOption::Auto,
                    supported_present_modes: &supported,
                }),
                save_states: Some(SaveStates {
                    availability: SaveStatesAvailability::Available,
                    active: StateSlot::One,
                    bindings: SaveStateBindings {
                        save_key: Some("F5"),
                        load_key: Some("F9"),
                        note: None,
                    },
                    cards: [
                        SlotCardState::Filled {
                            thumbnail: None,
                            relative_time: "2m ago",
                            absolute_time: "2026-12-30 13:40:00 UTC",
                            play_time: Some("01:14"),
                            loadable: true,
                        },
                        SlotCardState::Empty,
                        SlotCardState::Empty,
                        SlotCardState::Empty,
                    ],
                    ..SaveStates::default()
                }),
                controls: Some(ControlsState::default()),
                accessories: Some(AccessoriesState {
                    ports: [
                        PortAccessoryStatus {
                            port: 1,
                            device_name: Some("Pro Pad"),
                            gamepad_connected: true,
                            guest_connected: true,
                            host_haptics: PortHapticCapability::Supported,
                            ..Default::default()
                        },
                        PortAccessoryStatus::default(),
                        PortAccessoryStatus::default(),
                        PortAccessoryStatus::default(),
                    ],
                    active_p1: P1AccessoryChoice::RumblePak,
                    saved_p1: P1AccessoryChoice::RumblePak,
                    ..Default::default()
                }),
                controller_studio: Some(ControllerStudioState {
                    selected_port: 1,
                    pad_preview: LivePadPreview {
                        device_name: "Pro Pad",
                        family: ControllerFamily::StandardAbxy,
                        connected: true,
                        preset: ControllerPreset::ModernDualStick,
                        raw_stick_x: 0.0,
                        raw_stick_y: 0.0,
                        n64_stick_x: 0,
                        n64_stick_y: 0,
                        buttons_mask: 0,
                    },
                    active_preset: ControllerPreset::ModernDualStick,
                    deadzone_percent: 15,
                    bindings: &bindings,
                    glyph_set,
                    ..Default::default()
                }),
                live_stats: Some(LiveStats {
                    present_fps: Some(60.0),
                    vi_fps: Some(60.0),
                    frame_time_ms: Some(16.7),
                    requested_scale: 2,
                    actual_scale: 2,
                    predicted_raster: Some((1280, 960)),
                    graphics_backend: Some(backend_name),
                    ..Default::default()
                }),
                ..GameSnapshot::default()
            };
            for _ in 0..4 {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &backdrop,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width * 4),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
                let frame = ui.run_game(extent, 1.0, &snap);
                let prepared =
                    ui.prepare_gpu_frame(&device, &queue, format, frame.full_output, extent);
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback layer2 esc rail");
            let path = std::path::Path::new(&out_dir).join(file_name);
            fn64_render_reference::png_dump::write_png(&path, width, height, &rgba)
                .expect("write layer2 screenshot PNG");
        };

        render_shot(
            "esc-root-desktop-1280x760.png",
            (1280, 760),
            UiScaleMode::Compact,
            InputGlyphSet::KeyboardMouse,
            false,
        );
        render_shot(
            "esc-display-desktop-1280x760.png",
            (1280, 760),
            UiScaleMode::Compact,
            InputGlyphSet::KeyboardMouse,
            true,
        );
        render_shot(
            "esc-root-couch-720p.png",
            (1280, 720),
            UiScaleMode::Tv,
            InputGlyphSet::StandardAbxy,
            false,
        );
    }

    /// Headless wgpu screenshot proof for Layer 3 Free Games Shelf, Settings,
    /// and Enriched Catalog Metadata Display (`#1365`).
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn render_layer3_ux_screenshots() {
        use fn64_ui::couch::profile_picker::{Accent, BuiltInAvatar, ProfileAvatar, UserProfile};
        use fn64_ui::couch::{
            ControllerPreset, CouchGame, CouchHomeSnapshot, HomeSettingsUi, HomeTab,
            HomebrewCatalogState, HomebrewGameItem, HomebrewInstallStatus, HomebrewShelfUi,
            InputGlyphSet, LatencyPresetChoice, LaunchRoute, ThumbnailImage, UiScaleMode,
        };

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter =
            crate::present::pollster_block_on(instance.request_adapter(&Default::default()))
                .expect("host graphics adapter");
        let (device, queue) =
            crate::present::pollster_block_on(adapter.request_device(&Default::default()))
                .expect("host graphics device");
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;

        let out_dir = std::env::var_os("LAYER3_SCREENSHOT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("fn64-ux-layer3-screenshots"));
        std::fs::create_dir_all(&out_dir).expect("create layer3 screenshot dir");

        let covers_dir = std::env::var("LAYER3_COVERS_DIR").ok();
        let cover_files = [
            "hamlet-kart.png",
            "baja-challenge.png",
            "driving-strikers-64.png",
            "blobby64.png",
            "blocks-flash.png",
            "naval-combat-operations.png",
            "dead-ritual.png",
            "capture-the-flag.png",
        ];
        let decoded: Vec<Option<(u64, u32, u32, Vec<u8>)>> = cover_files
            .iter()
            .enumerate()
            .map(|(idx, file)| {
                let dir = covers_dir.as_deref()?;
                let bytes = std::fs::read(std::path::Path::new(dir).join(file)).ok()?;
                let img = fn64_render_wgpu::texture_pack::decode_png_strict(&bytes).ok()?;
                Some(((idx as u64) + 300, img.width(), img.height(), img.rgba8().to_vec()))
            })
            .collect();
        let thumb = |idx: usize| -> Option<ThumbnailImage<'_>> {
            decoded
                .get(idx)
                .and_then(|d| d.as_ref())
                .map(|(cid, w, h, rgba)| ThumbnailImage {
                    id: *cid,
                    width: *w,
                    height: *h,
                    rgba,
                })
        };

        let players = [UserProfile {
            id: "default".into(),
            name: "Player".into(),
            avatar: ProfileAvatar::BuiltIn {
                icon: BuiltInAvatar::ControllerPort,
            },
            accent: Accent::Gold,
            created_at_epoch_s: 0,
        }];

        let hb_entries = [
            HomebrewGameItem {
                id: "hamlet-kart",
                title: "Hamlet Kart",
                author: "themisterdragon",
                genre: "Kart Racing",
                license: "GPL-3.0",
                summary: Some("1-4P Shakespeare-themed arcade kart racer."),
                size_bytes: 4_767_744,
                format: "z64",
                status: HomebrewInstallStatus::Installed {
                    shelf_game_id: "hamlet-kart",
                },
                cover: thumb(0),
            },
            HomebrewGameItem {
                id: "baja-challenge",
                title: "Baja Challenge",
                author: "andre-bismara",
                genre: "Off-Road Racing",
                license: "Apache-2.0",
                summary: Some("Desert canyon off-road rally racing challenge."),
                size_bytes: 8_388_608,
                format: "z64",
                status: HomebrewInstallStatus::Downloading {
                    received_bytes: 4_800_000,
                    total_bytes: 8_388_608,
                },
                cover: thumb(1),
            },
            HomebrewGameItem {
                id: "driving-strikers-64",
                title: "Driving Strikers 64",
                author: "SpookyIluha",
                genre: "Car Soccer",
                license: "Unlicense",
                summary: Some("High-speed 4P arcade car soccer arena matches."),
                size_bytes: 16_547_840,
                format: "z64",
                status: HomebrewInstallStatus::Available,
                cover: thumb(2),
            },
            HomebrewGameItem {
                id: "blobby64",
                title: "Blobby64",
                author: "guidoscheffler",
                genre: "Sports",
                license: "GPL-2.0",
                summary: Some("Beach volleyball rallies for solo and couch play."),
                size_bytes: 2_097_152,
                format: "z64",
                status: HomebrewInstallStatus::Installed {
                    shelf_game_id: "blobby64",
                },
                cover: thumb(3),
            },
            HomebrewGameItem {
                id: "blocks-flash",
                title: "Blocks Flash",
                author: "AndreSparvolli",
                genre: "Puzzle",
                license: "MIT",
                summary: Some("Fast falling-block color chains and versus mode."),
                size_bytes: 1_572_864,
                format: "z64",
                status: HomebrewInstallStatus::Available,
                cover: thumb(4),
            },
            HomebrewGameItem {
                id: "naval-combat-operations",
                title: "Naval Combat Operations",
                author: "n64brew",
                genre: "Strategy",
                license: "MIT",
                summary: Some("Tactical fleet command across stormy seas."),
                size_bytes: 6_291_456,
                format: "z64",
                status: HomebrewInstallStatus::Verifying,
                cover: thumb(5),
            },
            HomebrewGameItem {
                id: "dead-ritual",
                title: "Dead Ritual",
                author: "n64brew",
                genre: "Survival Action",
                license: "MIT",
                summary: Some("Atmospheric first-person survival horror jam entry."),
                size_bytes: 12_582_912,
                format: "z64",
                status: HomebrewInstallStatus::Available,
                cover: thumb(6),
            },
            HomebrewGameItem {
                id: "capture-the-flag",
                title: "Capture the Flag",
                author: "n64brew",
                genre: "Arena Action",
                license: "BSD-3-Clause",
                summary: Some("Four-player split-screen red vs blue flag sprints."),
                size_bytes: 3_145_728,
                format: "z64",
                status: HomebrewInstallStatus::Available,
                cover: thumb(7),
            },
        ];

        let games = [
            CouchGame {
                id: "hamlet-kart",
                title: "Hamlet Kart",
                raw_title: Some("HAMLET_KART_V1"),
                genre: Some("Kart Racing"),
                year: Some(2025),
                developer: Some("themisterdragon"),
                players: Some("1-4P"),
                summary: Some("Shakespeare-themed four-player kart racer with drifting, boosts, and castle circuits."),
                detail: Some("Recently played"),
                disambiguator: None,
                content_hash: "hamlet-kart",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: true,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: true,
                duplicate_count: 0,
                custom_cover: thumb(0),
                has_custom_cover: thumb(0).is_some(),
            },
            CouchGame {
                id: "baja-challenge",
                title: "Baja Challenge",
                raw_title: None,
                genre: Some("Racing"),
                year: Some(2024),
                developer: Some("andre-bismara"),
                players: Some("1-2P"),
                summary: Some("Desert canyon rally trucks tackling dusty mountain trails."),
                detail: Some("Recently played"),
                disambiguator: None,
                content_hash: "baja-challenge",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: false,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: false,
                duplicate_count: 0,
                custom_cover: thumb(1),
                has_custom_cover: thumb(1).is_some(),
            },
            CouchGame {
                id: "driving-strikers",
                title: "Driving Strikers 64",
                raw_title: None,
                genre: Some("Sports"),
                year: Some(2024),
                developer: Some("SpookyIluha"),
                players: Some("1-4P"),
                summary: Some("High-speed rocket car soccer across colorful stadium arenas."),
                detail: Some("Added by you"),
                disambiguator: None,
                content_hash: "driving-strikers",
                native: NativeStatus::InstantReady,
                native_elapsed: None,
                recent: false,
                available: true,
                launch_route: LaunchRoute::Unknown,
                favorite: false,
                duplicate_count: 0,
                custom_cover: thumb(2),
                has_custom_cover: thumb(2).is_some(),
            },
            CouchGame {
                id: "blobby64",
                title: "Blobby64",
                raw_title: None,
                genre: Some("Sports"),
                year: Some(2023),
                developer: Some("guidoscheffler"),
                players: Some("1-2P"),
                summary: Some("Crisp beach volleyball matches with physics rallies."),
                detail: Some("Added by you"),
                disambiguator: None,
                content_hash: "blobby64",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: false,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: false,
                duplicate_count: 0,
                custom_cover: thumb(3),
                has_custom_cover: thumb(3).is_some(),
            },
            CouchGame {
                id: "blocks-flash",
                title: "Blocks Flash",
                raw_title: None,
                genre: Some("Puzzle"),
                year: Some(2024),
                developer: Some("AndreSparvolli"),
                players: Some("1-2P"),
                summary: Some("Falling-block puzzle action with chained combos."),
                detail: Some("Added by you"),
                disambiguator: None,
                content_hash: "blocks-flash",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: false,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: false,
                duplicate_count: 0,
                custom_cover: thumb(4),
                has_custom_cover: thumb(4).is_some(),
            },
            CouchGame {
                id: "naval-combat",
                title: "Naval Combat Operations",
                raw_title: None,
                genre: Some("Action"),
                year: Some(2024),
                developer: Some("n64brew"),
                players: Some("1P"),
                summary: Some("Tactical naval missions across twilight waters."),
                detail: Some("Added by you"),
                disambiguator: None,
                content_hash: "naval-combat",
                native: NativeStatus::Compiling,
                native_elapsed: Some(Duration::from_secs(14)),
                recent: false,
                available: true,
                launch_route: LaunchRoute::BuildingAndWait,
                favorite: false,
                duplicate_count: 0,
                custom_cover: thumb(5),
                has_custom_cover: thumb(5).is_some(),
            },
            CouchGame {
                id: "dead-ritual",
                title: "Dead Ritual",
                raw_title: None,
                genre: Some("Action"),
                year: Some(2024),
                developer: Some("n64brew"),
                players: Some("1P"),
                summary: Some("Atmospheric first-person survival exploration."),
                detail: Some("Added by you"),
                disambiguator: None,
                content_hash: "dead-ritual",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: false,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: false,
                duplicate_count: 0,
                custom_cover: thumb(6),
                has_custom_cover: thumb(6).is_some(),
            },
            CouchGame {
                id: "capture-flag",
                title: "Capture the Flag",
                raw_title: None,
                genre: Some("Action"),
                year: Some(2024),
                developer: Some("n64brew"),
                players: Some("1-4P"),
                summary: Some("Four-player team capture sprints."),
                detail: Some("Added by you"),
                disambiguator: None,
                content_hash: "capture-flag",
                native: NativeStatus::InstantReady,
                native_elapsed: None,
                recent: false,
                available: true,
                launch_route: LaunchRoute::Unknown,
                favorite: false,
                duplicate_count: 0,
                custom_cover: thumb(7),
                has_custom_cover: thumb(7).is_some(),
            },
        ];

        let folders = ["~/ROMs/N64", "/Volumes/Retro/Homebrew"];
        let home_settings = HomeSettingsUi {
            aspect: GameAspect::Wide16x9,
            filter: ViewFilter::Clean,
            msaa: fn64_ui::MsaaMode::X4,
            volume_percent: 85,
            muted: false,
            mute_on_unfocus: true,
            latency_preset: LatencyPresetChoice::Low,
            controller_preset: ControllerPreset::ModernDualStick,
            deadzone_percent: 15,
            rumble_enabled: true,
            default_roms_dir: "~/.local/share/fn64/roms",
            library_folders: &folders,
            app_version: env!("CARGO_PKG_VERSION"),
            engine_summary: "Native AOT",
        };

        let render_home_shot = |file_name: &str,
                                extent: (u32, u32),
                                scale_mode: UiScaleMode,
                                tab: HomeTab,
                                options_open: bool,
                                snap: &CouchHomeSnapshot<'_>| {
            let (width, height) = extent;
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(file_name),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(scale_mode);
            ui.select_home_tab(tab);
            ui.set_home_options_open(options_open);
            for _ in 0..4 {
                let frame = ui.run_home(extent, 1.0, snap);
                let prepared =
                    ui.prepare_gpu_frame(&device, &queue, format, frame.full_output, extent);
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback layer3 screenshot");
            let path = std::path::Path::new(&out_dir).join(file_name);
            fn64_render_reference::png_dump::write_png(&path, width, height, &rgba)
                .expect("write layer3 screenshot PNG");
        };

        let freegames_desktop = CouchHomeSnapshot {
            games: &games,
            profiles: &players,
            active_player: Some("default"),
            glyph_set: InputGlyphSet::KeyboardMouse,
            auto_fetch_art: true,
            homebrew: Some(HomebrewShelfUi {
                open: true,
                catalog: HomebrewCatalogState::Ready,
                entries: &hb_entries,
                busy_id: Some("baja-challenge"),
                notice: None,
            }),
            ..CouchHomeSnapshot::default()
        };
        render_home_shot(
            "freegames-desktop-1280x760.png",
            (1280, 760),
            UiScaleMode::Compact,
            HomeTab::Library,
            false,
            &freegames_desktop,
        );

        let freegames_couch = CouchHomeSnapshot {
            glyph_set: InputGlyphSet::StandardAbxy,
            ..freegames_desktop.clone()
        };
        render_home_shot(
            "freegames-couch-720p.png",
            (1280, 720),
            UiScaleMode::Tv,
            HomeTab::Library,
            false,
            &freegames_couch,
        );

        let settings_snap = CouchHomeSnapshot {
            games: &games,
            profiles: &players,
            active_player: Some("default"),
            glyph_set: InputGlyphSet::KeyboardMouse,
            auto_fetch_art: true,
            controller: Some("8BitDo Pro 2"),
            automatic_native: Some(true),
            play_while_building: Some(true),
            home_settings: Some(home_settings),
            ..CouchHomeSnapshot::default()
        };
        render_home_shot(
            "settings-desktop-1280x760.png",
            (1280, 760),
            UiScaleMode::Compact,
            HomeTab::Settings,
            false,
            &settings_snap,
        );

        let home_options_snap = CouchHomeSnapshot {
            games: &games,
            profiles: &players,
            active_player: Some("default"),
            glyph_set: InputGlyphSet::KeyboardMouse,
            auto_fetch_art: true,
            ..CouchHomeSnapshot::default()
        };
        render_home_shot(
            "home-options-metadata-1280x760.png",
            (1280, 760),
            UiScaleMode::Compact,
            HomeTab::Library,
            true,
            &home_options_snap,
        );
    }

    /// Headless wgpu screenshot proof for Multiplayer Phase 2 (#1380):
    /// - `lobby-desktop-1280x760.png` (1280x760 @ 1.0x)
    /// - `staging-desktop-1280x760.png` (1280x760 @ 1.0x)
    /// - `ingame-playing-1280x760.png` (1280x760 @ 1.0x)
    /// - `staging-couch-720p.png` (1280x720 @ 1.5x -> 853x480 logical)
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn render_multiplayer_1380_screenshots() {
        use fn64_ui::couch::{
            CouchHomeSnapshot, HomeTab, InputGlyphSet, LinkQuality, MemberGame, OpenRoomItem,
            OpenRoomStatus, RoomInfo, RoomMember, RoomPhase, UiScaleMode, VoiceModeChoice,
            VoicePeerUi, VoiceState,
        };

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter =
            crate::present::pollster_block_on(instance.request_adapter(&Default::default()))
                .expect("host graphics adapter");
        let (device, queue) =
            crate::present::pollster_block_on(adapter.request_device(&Default::default()))
                .expect("host graphics device");
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;

        let out_dir = std::env::var_os("MULTIPLAYER_1380_SCREENSHOT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("fn64-multiplayer-1380-screenshots"));
        std::fs::create_dir_all(&out_dir).expect("create multiplayer 1380 screenshot dir");

        let make_game_backdrop = |width: u32, height: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (width * height * 4) as usize];
            let wf = width as f32;
            let hf = height as f32;
            for y in 0..height {
                let fy = y as f32 / hf;
                for x in 0..width {
                    let fx = x as f32 / wf;
                    let idx = ((y * width + x) * 4) as usize;
                    let in_4x3 = fx >= 0.125 && fx <= 0.875;
                    let (r, g, b) = if !in_4x3 {
                        (6, 7, 10)
                    } else if fy < 0.44 {
                        let t = fy / 0.44;
                        let r = (18.0 + 30.0 * t) as u8;
                        let g = (24.0 + 34.0 * t) as u8;
                        let b = (48.0 + 46.0 * t) as u8;
                        (r, g, b)
                    } else {
                        let road_t = (fy - 0.44) / 0.56;
                        let dist = (fx - 0.50).abs();
                        let half_w = 0.05 + road_t * 0.24;
                        if dist < half_w {
                            let stripe = (dist < 0.008) && (((road_t * 14.0) as i32) % 2 == 0);
                            if stripe {
                                (206, 174, 62)
                            } else {
                                (42, 46, 58)
                            }
                        } else if dist < half_w + 0.016 {
                            let curb = ((road_t * 16.0) as i32) % 2 == 0;
                            if curb { (194, 46, 52) } else { (226, 228, 234) }
                        } else {
                            let band = ((road_t * 12.0) as i32) % 2 == 0;
                            if band { (28, 86, 62) } else { (22, 72, 52) }
                        }
                    };
                    buf[idx] = r;
                    buf[idx + 1] = g;
                    buf[idx + 2] = b;
                    buf[idx + 3] = 255;
                }
            }
            buf
        };

        let render_home_shot = |file_name: &str,
                                extent: (u32, u32),
                                scale_mode: UiScaleMode,
                                snap: &CouchHomeSnapshot<'_>| {
            let (width, height) = extent;
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(file_name),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(scale_mode);
            ui.select_home_tab(HomeTab::Multiplayer);
            for _ in 0..4 {
                let frame = ui.run_home(extent, 1.0, snap);
                let prepared =
                    ui.prepare_gpu_frame(&device, &queue, format, frame.full_output, extent);
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback multiplayer home screenshot");
            let path = std::path::Path::new(&out_dir).join(file_name);
            fn64_render_reference::png_dump::write_png(&path, width, height, &rgba)
                .expect("write multiplayer screenshot PNG");
        };

        let profiles = [fn64_ui::couch::profile_picker::UserProfile {
            id: "jer".into(),
            name: "Jeremy".into(),
            avatar: fn64_ui::couch::profile_picker::ProfileAvatar::BuiltIn {
                icon: fn64_ui::couch::profile_picker::BuiltInAvatar::ControllerPort,
            },
            accent: fn64_ui::couch::profile_picker::Accent::Gold,
            created_at_epoch_s: 0,
        }];

        // 1. Lobby Desktop (1280x760)
        let lobby_rooms = [
            OpenRoomItem {
                code: "K7M9P2",
                game_title: "Hamlet Kart",
                host_name: "Maya",
                seated_count: 2,
                max_seats: 4,
                ping_ms: Some(18),
                region: Some("US-East"),
                library_match: true,
                rom_sha256: "1111222233334444",
                voice_enabled: true,
                cheats_enabled: false,
                in_match: false,
                status: OpenRoomStatus::Joinable,
                custom_cover: None,
            },
            OpenRoomItem {
                code: "D4S5T6",
                game_title: "Driving Strikers 64",
                host_name: "Devon",
                seated_count: 3,
                max_seats: 4,
                ping_ms: Some(24),
                region: Some("US-East"),
                library_match: true,
                rom_sha256: "2222333344445555",
                voice_enabled: true,
                cheats_enabled: false,
                in_match: false,
                status: OpenRoomStatus::Joinable,
                custom_cover: None,
            },
            OpenRoomItem {
                code: "C3F4G5",
                game_title: "Capture the Flag",
                host_name: "Riku",
                seated_count: 2,
                max_seats: 4,
                ping_ms: Some(42),
                region: Some("US-West"),
                library_match: true,
                rom_sha256: "3333444455556666",
                voice_enabled: true,
                cheats_enabled: true,
                in_match: false,
                status: OpenRoomStatus::Joinable,
                custom_cover: None,
            },
            OpenRoomItem {
                code: "N5V6W7",
                game_title: "Naval Combat Operations",
                host_name: "Kenji",
                seated_count: 2,
                max_seats: 4,
                ping_ms: Some(48),
                region: Some("US-West"),
                library_match: false,
                rom_sha256: "4444555566667777",
                voice_enabled: false,
                cheats_enabled: false,
                in_match: false,
                status: OpenRoomStatus::WrongVersion,
                custom_cover: None,
            },
            OpenRoomItem {
                code: "B7L8M9",
                game_title: "Blobby64",
                host_name: "Sora",
                seated_count: 1,
                max_seats: 4,
                ping_ms: Some(76),
                region: Some("EU-West"),
                library_match: false,
                rom_sha256: "5555666677778888",
                voice_enabled: false,
                cheats_enabled: false,
                in_match: false,
                status: OpenRoomStatus::RomRequired,
                custom_cover: None,
            },
            OpenRoomItem {
                code: "M2N3P4",
                game_title: "Baja Challenge",
                host_name: "Tessa",
                seated_count: 4,
                max_seats: 4,
                ping_ms: Some(21),
                region: Some("US-East"),
                library_match: true,
                rom_sha256: "6666777788889999",
                voice_enabled: true,
                cheats_enabled: false,
                in_match: true,
                status: OpenRoomStatus::InMatch,
                custom_cover: None,
            },
        ];
        let lobby_snap = CouchHomeSnapshot {
            profiles: &profiles,
            active_player: Some("jer"),
            open_rooms: &lobby_rooms,
            relay_url: "wss://relay.fn64.app",
            relay_rtt_ms: Some(18),
            relay_region: Some("US-East"),
            glyph_set: InputGlyphSet::KeyboardMouse,
            ..CouchHomeSnapshot::default()
        };
        render_home_shot(
            "lobby-desktop-1280x760.png",
            (1280, 760),
            UiScaleMode::Compact,
            &lobby_snap,
        );

        // 2 & 4. Room Staging Desktop (1280x760) + Couch TV 720p (1280x720 @ 1.5x -> 853x480 logical)
        let staging_members = [
            RoomMember {
                id: 0,
                name: "Jeremy",
                seat: Some(1),
                game: MemberGame::Ready,
                ping_ms: None,
                me: true,
                host: true,
                chat_muted: false,
                ready: true,
                region: None,
            },
            RoomMember {
                id: 1,
                name: "Maya",
                seat: Some(2),
                game: MemberGame::Ready,
                ping_ms: Some(18),
                me: false,
                host: false,
                chat_muted: false,
                ready: true,
                region: Some("US-East"),
            },
            RoomMember {
                id: 2,
                name: "Devon",
                seat: Some(3),
                game: MemberGame::Ready,
                ping_ms: Some(24),
                me: false,
                host: false,
                chat_muted: false,
                ready: false,
                region: None,
            },
        ];
        let voice_peers = [
            VoicePeerUi {
                member_id: 1,
                speaking: true,
                level_pct: 76,
                muted: false,
                volume_pct: 100,
            },
            VoicePeerUi {
                member_id: 2,
                speaking: false,
                level_pct: 0,
                muted: true,
                volume_pct: 80,
            },
        ];
        let voice_state = VoiceState {
            mode: VoiceModeChoice::PushToTalk,
            muted: false,
            deafened: false,
            ptt_active: false,
            local_speaking: false,
            local_level_pct: 58,
            input_device: Some("MacBook Pro Mic"),
            input_devices: &["MacBook Pro Mic"],
            status: None,
            peers: &voice_peers,
        };
        let staging_room = RoomInfo {
            code: "K7M9P2",
            is_host: true,
            game: Some("Hamlet Kart"),
            members: &staging_members,
            phase: RoomPhase::Lobby,
            start_block: None,
            voice: Some(voice_state),
            game_cover_hash: "1111222233334444",
            ..RoomInfo::default()
        };
        let staging_chat = [
            ChatLine {
                author: "",
                text: "Maya joined as P2 - Devon joined as P3",
                seat: None,
                received_at_unix_secs: 41_520,
            },
            ChatLine {
                author: "Maya",
                text: "All set on Hamlet Kart. Ready whenever you are.",
                seat: Some(2),
                received_at_unix_secs: 41_520,
            },
            ChatLine {
                author: "Devon",
                text: "Controller picked up right away. Keeping mic muted for a second.",
                seat: Some(3),
                received_at_unix_secs: 41_520,
            },
            ChatLine {
                author: "Jeremy",
                text: "Sounds good, launching Elsinore GP with 3 players.",
                seat: Some(1),
                received_at_unix_secs: 41_580,
            },
            ChatLine {
                author: "Maya",
                text: "Ready!",
                seat: Some(2),
                received_at_unix_secs: 41_580,
            },
            ChatLine {
                author: "Devon",
                text: "Ready as well. Let's run it.",
                seat: Some(3),
                received_at_unix_secs: 41_640,
            },
        ];
        let staging_desktop_snap = CouchHomeSnapshot {
            profiles: &profiles,
            active_player: Some("jer"),
            room: Some(staging_room),
            chat: &staging_chat,
            glyph_set: InputGlyphSet::KeyboardMouse,
            ptt_key_label: Some("V"),
            ..CouchHomeSnapshot::default()
        };
        render_home_shot(
            "staging-desktop-1280x760.png",
            (1280, 760),
            UiScaleMode::Compact,
            &staging_desktop_snap,
        );

        let couch_chat = [
            ChatLine {
                author: "",
                text: "Maya joined as P2 - Devon joined as P3",
                seat: None,
                received_at_unix_secs: 41_520,
            },
            ChatLine {
                author: "Maya",
                text: "Ready whenever you are.",
                seat: Some(2),
                received_at_unix_secs: 41_520,
            },
            ChatLine {
                author: "Devon",
                text: "Pad is synced.",
                seat: Some(3),
                received_at_unix_secs: 41_580,
            },
            ChatLine {
                author: "Jeremy",
                text: "Starting Elsinore GP!",
                seat: Some(1),
                received_at_unix_secs: 41_640,
            },
            ChatLine {
                author: "Maya",
                text: "Ready!",
                seat: Some(2),
                received_at_unix_secs: 41_640,
            },
        ];
        let staging_couch_snap = CouchHomeSnapshot {
            profiles: &profiles,
            active_player: Some("jer"),
            room: Some(staging_room),
            chat: &couch_chat,
            glyph_set: InputGlyphSet::StandardAbxy,
            ..CouchHomeSnapshot::default()
        };
        render_home_shot(
            "staging-couch-720p.png",
            (1280, 720),
            UiScaleMode::Tv,
            &staging_couch_snap,
        );

        // 3. In-Game Playing HUD (1280x760 @ 1.0x): full-bleed game + speaker pill + 3-line click-through toasts
        {
            let (width, height) = (1280u32, 760u32);
            let backdrop = make_game_backdrop(width, height);
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("ingame-playing-1280x760.png"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let mut ui = CouchUi::new();
            let playing_chat = [
                ChatLine {
                    author: "Devon",
                    text: "Watch the ice turn on lap 2",
                    seat: Some(3),
                    received_at_unix_secs: 997,
                },
                ChatLine {
                    author: "Maya",
                    text: "Nice save!",
                    seat: Some(2),
                    received_at_unix_secs: 999,
                },
                ChatLine {
                    author: "Jeremy",
                    text: "One more race after this?",
                    seat: Some(1),
                    received_at_unix_secs: 1000,
                },
            ];
            let playing_room = RoomInfo {
                phase: RoomPhase::Playing,
                link: Some(LinkQuality {
                    delay_ms: 33,
                    ping_ms: 18,
                }),
                ..staging_room
            };
            let playing_snap = GameSnapshot {
                game_title: Some("Hamlet Kart"),
                in_match: true,
                room: Some(playing_room),
                chat: &playing_chat,
                now_unix_secs: 1000,
                ..GameSnapshot::default()
            };
            for _ in 0..4 {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &backdrop,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width * 4),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
                let frame = ui.run_game((width, height), 1.0, &playing_snap);
                let prepared = ui.prepare_gpu_frame(
                    &device,
                    &queue,
                    format,
                    frame.full_output,
                    (width, height),
                );
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback ingame playing HUD");
            let path = std::path::Path::new(&out_dir).join("ingame-playing-1280x760.png");
            fn64_render_reference::png_dump::write_png(&path, width, height, &rgba)
                .expect("write ingame playing PNG");
        }
    }

    #[test]
    fn set_ui_scale_mode_routes_to_video_config() {
        for mode in fn64_ui::couch::UiScaleMode::ALL {
            assert_eq!(
                classify_additive_command(&CouchCommand::SetUiScaleMode(mode)),
                Some(CommandRoute::VideoConfig)
            );
        }
    }

    /// Headless wgpu verification proof captures for #1410 (3-stop scale +
    /// narrow/gamepad decoupling + pinned modal footers + Esc rail breathing room).
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn render_fn64_1410_scale_proof_screenshots() {
        use fn64_ui::couch::profile_picker::{Accent, BuiltInAvatar, ProfileAvatar, UserProfile};
        use fn64_ui::couch::{
            ControllerPreset, CouchHomeSnapshot, GameAudio, HomeSettingsUi, HomeTab,
            InputGlyphSet, MemberGame, OpenRoomItem, OpenRoomStatus, RoomInfo, RoomMember,
            RoomPhase, UiScaleMode, VoiceModeChoice, VoicePeerUi, VoiceState,
        };

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter =
            crate::present::pollster_block_on(instance.request_adapter(&Default::default()))
                .expect("host graphics adapter");
        let (device, queue) =
            crate::present::pollster_block_on(adapter.request_device(&Default::default()))
                .expect("host graphics device");
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;

        let out_dir = std::env::var_os("PROOFS_1410_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("fn64-proofs-1410"));
        std::fs::create_dir_all(&out_dir).expect("create proofs-1410 dir");

        let players = [UserProfile {
            id: "default".into(),
            name: "River".into(),
            avatar: ProfileAvatar::BuiltIn {
                icon: BuiltInAvatar::ControllerPort,
            },
            accent: Accent::Gold,
            created_at_epoch_s: 0,
        }];
        let folders = ["/roms/n64", "/mnt/retro/classics"];
        let home_settings = HomeSettingsUi {
            aspect: GameAspect::FourThree,
            filter: ViewFilter::Clean,
            msaa: fn64_ui::MsaaMode::X4,
            volume_percent: 80,
            muted: false,
            mute_on_unfocus: true,
            latency_preset: LatencyPresetChoice::Low,
            controller_preset: ControllerPreset::ModernDualStick,
            deadzone_percent: 15,
            rumble_enabled: true,
            default_roms_dir: "/profile/roms",
            library_folders: &folders,
            app_version: env!("CARGO_PKG_VERSION"),
            engine_summary: "Native AOT",
        };

        let render_home = |file_name: &str,
                           extent: (u32, u32),
                           scale_mode: UiScaleMode,
                           tab: HomeTab,
                           snap: &CouchHomeSnapshot<'_>| {
            let (width, height) = extent;
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(file_name),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(scale_mode);
            ui.select_home_tab(tab);
            for _ in 0..4 {
                let frame = ui.run_home(extent, 1.0, snap);
                let prepared =
                    ui.prepare_gpu_frame(&device, &queue, format, frame.full_output, extent);
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback home proof");
            fn64_render_reference::png_dump::write_png(&out_dir.join(file_name), width, height, &rgba)
                .expect("write proof png");
        };

        // 1. Settings across all 3 stops at 1280x720.
        let settings_snap = CouchHomeSnapshot {
            profiles: &players,
            active_player: Some("default"),
            glyph_set: InputGlyphSet::KeyboardMouse,
            auto_fetch_art: true,
            controller: Some("Pro Pad"),
            automatic_native: Some(true),
            play_while_building: Some(true),
            home_settings: Some(home_settings),
            ..CouchHomeSnapshot::default()
        };
        for (name, mode) in [
            ("settings-1280x720-compact.png", UiScaleMode::Compact),
            ("settings-1280x720-couch.png", UiScaleMode::Couch),
            ("settings-1280x720-tv.png", UiScaleMode::Tv),
        ] {
            render_home(name, (1280, 720), mode, HomeTab::Settings, &settings_snap);
        }

        // 2. Room Staging: KB/mouse at Couch 1.25x & TV 1.5x (proves desktop controls stay visible),
        //    plus Gamepad at TV 1.5x (proves voice mode selector stays interactive).
        let members = [
            RoomMember {
                id: 0,
                name: "River",
                seat: Some(1),
                game: MemberGame::Ready,
                ping_ms: None,
                me: true,
                host: true,
                chat_muted: false,
                ready: true,
                region: None,
            },
            RoomMember {
                id: 1,
                name: "Maya",
                seat: Some(2),
                game: MemberGame::Ready,
                ping_ms: Some(18),
                me: false,
                host: false,
                chat_muted: false,
                ready: true,
                region: Some("US-East"),
            },
        ];
        let peers = [VoicePeerUi {
            member_id: 1,
            speaking: true,
            level_pct: 72,
            muted: false,
            volume_pct: 100,
        }];
        let room = RoomInfo {
            code: "K7M9P2",
            is_host: true,
            game: Some("Hamlet Kart"),
            members: &members,
            phase: RoomPhase::Lobby,
            voice: Some(VoiceState {
                mode: VoiceModeChoice::PushToTalk,
                muted: false,
                deafened: false,
                ptt_active: false,
                local_speaking: false,
                local_level_pct: 54,
                input_device: Some("Studio Mic"),
                input_devices: &["Studio Mic"],
                status: None,
                peers: &peers,
            }),
            ..RoomInfo::default()
        };
        let chat = [ChatLine {
            author: "Maya",
            text: "Ready whenever you are!",
            seat: Some(2),
            received_at_unix_secs: 41_520,
        }];
        let room_kb = CouchHomeSnapshot {
            profiles: &players,
            active_player: Some("default"),
            room: Some(room),
            chat: &chat,
            glyph_set: InputGlyphSet::KeyboardMouse,
            ptt_key_label: Some("V"),
            ..CouchHomeSnapshot::default()
        };
        render_home(
            "room-kb-1280x720-couch.png",
            (1280, 720),
            UiScaleMode::Couch,
            HomeTab::Multiplayer,
            &room_kb,
        );
        render_home(
            "room-kb-1280x720-tv.png",
            (1280, 720),
            UiScaleMode::Tv,
            HomeTab::Multiplayer,
            &room_kb,
        );
        let room_pad = CouchHomeSnapshot {
            glyph_set: InputGlyphSet::StandardAbxy,
            ..room_kb.clone()
        };
        render_home(
            "room-gamepad-1280x720-tv.png",
            (1280, 720),
            UiScaleMode::Tv,
            HomeTab::Multiplayer,
            &room_pad,
        );

        // 3. Join Modal with overflowing Open Rooms list (proves footer stays pinned on-screen).
        let open_rooms = [
            OpenRoomItem {
                code: "AA11BB",
                game_title: "Hamlet Kart",
                host_name: "Maya",
                seated_count: 2,
                max_seats: 4,
                ping_ms: Some(18),
                region: Some("US-East"),
                library_match: true,
                status: OpenRoomStatus::Joinable,
                ..Default::default()
            },
            OpenRoomItem {
                code: "CC22DD",
                game_title: "Baja Challenge",
                host_name: "Riku",
                seated_count: 3,
                max_seats: 4,
                ping_ms: Some(32),
                region: Some("US-West"),
                library_match: true,
                status: OpenRoomStatus::Joinable,
                ..Default::default()
            },
            OpenRoomItem {
                code: "EE33FF",
                game_title: "Blocks Flash",
                host_name: "Kenji",
                seated_count: 1,
                max_seats: 4,
                ping_ms: Some(44),
                region: Some("EU-West"),
                library_match: false,
                status: OpenRoomStatus::RomRequired,
                ..Default::default()
            },
            OpenRoomItem {
                code: "GG44HH",
                game_title: "Blobby64",
                host_name: "Sora",
                seated_count: 2,
                max_seats: 4,
                ping_ms: Some(55),
                region: Some("US-East"),
                library_match: true,
                status: OpenRoomStatus::Joinable,
                ..Default::default()
            },
        ];
        let join_snap = CouchHomeSnapshot {
            profiles: &players,
            active_player: Some("default"),
            join_modal_open: true,
            open_rooms: &open_rooms,
            glyph_set: InputGlyphSet::KeyboardMouse,
            ..CouchHomeSnapshot::default()
        };
        render_home(
            "join-modal-1280x720-couch.png",
            (1280, 720),
            UiScaleMode::Couch,
            HomeTab::Multiplayer,
            &join_snap,
        );
        render_home(
            "join-modal-1280x720-tv.png",
            (1280, 720),
            UiScaleMode::Tv,
            HomeTab::Multiplayer,
            &join_snap,
        );

        // 4. Esc Command Rail Root at 1280x720 Couch 1.25x & TV 1.5x (proves footer breathing room).
        let rail_snap = GameSnapshot {
            game_title: Some("Hamlet Kart"),
            engine: EngineMode::LocalNativeAot,
            native: NativeStatus::Ready,
            fps: Some(60.0),
            glyph_set: InputGlyphSet::StandardAbxy,
            game_audio: Some(GameAudio {
                volume_percent: 80,
                muted: false,
            }),
            ..GameSnapshot::default()
        };
        for (file_name, mode) in [
            ("esc-rail-1280x720-couch.png", UiScaleMode::Couch),
            ("esc-rail-1280x720-tv.png", UiScaleMode::Tv),
        ] {
            let (width, height) = (1280u32, 720u32);
            let mut backdrop = vec![0u8; (width * height * 4) as usize];
            for y in 0..height {
                for x in 0..width {
                    let idx = ((y * width + x) * 4) as usize;
                    backdrop[idx] = 16 + ((x * 24) / width) as u8;
                    backdrop[idx + 1] = 22 + ((y * 28) / height) as u8;
                    backdrop[idx + 2] = 36 + (((x + y) * 20) / (width + height)) as u8;
                    backdrop[idx + 3] = 255;
                }
            }
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(file_name),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.set_quick_drawer_open(true);
            std::thread::sleep(Duration::from_millis(160));
            for _ in 0..4 {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &backdrop,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width * 4),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
                let frame = ui.run_game((width, height), 1.0, &rail_snap);
                let prepared = ui.prepare_gpu_frame(
                    &device,
                    &queue,
                    format,
                    frame.full_output,
                    (width, height),
                );
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback esc rail proof");
            fn64_render_reference::png_dump::write_png(&out_dir.join(file_name), width, height, &rgba)
                .expect("write esc rail proof png");
        }
    }

    /// Headless wgpu proof PNG suite for #1411 (Screen-by-Screen Form Polish Sweep)
    /// rendered at `1280x720` across both `Couch (1.25x)` and `TV (1.5x)`.
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn render_1411_form_polish_proof_pngs() {
        use fn64_ui::couch::profile_picker::{Accent, BuiltInAvatar, ProfileAvatar, UserProfile};
        use fn64_ui::couch::{
            AccessoriesState, BuildCenterUi, BuildQueueRow, BuildTrialUi, CheatRuleItem,
            ControllerFamily, ControllerPreset, ControllerStudioState, ControlsState, CouchGame,
            CouchHomeSnapshot, GameAudio, GameSettingsModalState, HomeSettingsUi, HomeTab,
            InputGlyphSet, LaunchRoute, LivePadPreview, MemberGame, P1AccessoryChoice,
            PortAccessoryStatus, PortHapticCapability, RemapListeningState, RoomInfo, RoomMember,
            RoomPhase, SaveChipChoice, SaveStates, SaveStatesAvailability, SlotCardState,
            StateSlot, StickCalibrationUiState, UiScaleMode, VisualsState,
        };
        use fn64_ui::model::N64Button;

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter =
            crate::present::pollster_block_on(instance.request_adapter(&Default::default()))
                .expect("host graphics adapter");
        let (device, queue) =
            crate::present::pollster_block_on(adapter.request_device(&Default::default()))
                .expect("host graphics device");
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;

        let out_dir = proof_dir_from_env()
            .unwrap_or_else(|| std::env::temp_dir().join("fn64-proofs-1411"));
        std::fs::create_dir_all(&out_dir).expect("create 1411 proof dir");

        let (width, height) = (1280u32, 720u32);

        let mut game_backdrop = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            let fy = y as f32 / height as f32;
            for x in 0..width {
                let fx = x as f32 / width as f32;
                let idx = ((y * width + x) * 4) as usize;
                let r = (20.0 + fy * 46.0) as u8;
                let g = (30.0 + fx * 38.0 + fy * 24.0) as u8;
                let b = (52.0 + (1.0 - fy) * 42.0) as u8;
                game_backdrop[idx..idx + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }

        let make_target = |label: &str| {
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            (tex, view)
        };

        let find_label = |shapes: &[egui::epaint::ClippedShape], needle: &str| -> Option<egui::Pos2> {
            fn walk(shape: &egui::Shape, needle: &str) -> Option<egui::Pos2> {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == needle => {
                        Some(t.visual_bounding_rect().center())
                    }
                    egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|c| walk(&c.shape, needle))
        };

        let click_at = |ui: &mut CouchUi, pos: egui::Pos2| {
            ui.push_event(egui::Event::PointerMoved(pos));
            ui.push_event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
            ui.push_event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
        };

        let click_label_home = |ui: &mut CouchUi, snap: &CouchHomeSnapshot<'_>, needle: &str| {
            let mut target = None;
            for _ in 0..2 {
                let frame = ui.run_home((width, height), 1.0, snap);
                target = find_label(&frame.full_output.shapes, needle);
                let prepared = ui.prepare_gpu_frame(
                    &device,
                    &queue,
                    format,
                    frame.full_output,
                    (width, height),
                );
                ui.finish_gpu_frame(prepared);
            }
            if let Some(pos) = target {
                click_at(ui, pos);
            }
        };

        let click_label_game = |ui: &mut CouchUi, snap: &GameSnapshot<'_>, needle: &str| {
            let mut target = None;
            for _ in 0..2 {
                let frame = ui.run_game((width, height), 1.0, snap);
                target = find_label(&frame.full_output.shapes, needle);
                let prepared = ui.prepare_gpu_frame(
                    &device,
                    &queue,
                    format,
                    frame.full_output,
                    (width, height),
                );
                ui.finish_gpu_frame(prepared);
            }
            if let Some(pos) = target {
                click_at(ui, pos);
            }
        };

        let render_home_png = |name: &str, ui: &mut CouchUi, snap: &CouchHomeSnapshot<'_>| {
            let (tex, view) = make_target(name);
            for _ in 0..4 {
                let frame = ui.run_home((width, height), 1.0, snap);
                let prepared = ui.prepare_gpu_frame(
                    &device,
                    &queue,
                    format,
                    frame.full_output,
                    (width, height),
                );
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback home proof");
            fn64_render_reference::png_dump::write_png(&out_dir.join(name), width, height, &rgba)
                .expect("write home proof png");
        };

        let render_game_png = |name: &str, ui: &mut CouchUi, snap: &GameSnapshot<'_>| {
            let (tex, view) = make_target(name);
            for _ in 0..4 {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &game_backdrop,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width * 4),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
                let frame = ui.run_game((width, height), 1.0, snap);
                let prepared = ui.prepare_gpu_frame(
                    &device,
                    &queue,
                    format,
                    frame.full_output,
                    (width, height),
                );
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback game proof");
            fn64_render_reference::png_dump::write_png(&out_dir.join(name), width, height, &rgba)
                .expect("write game proof png");
        };

        let games = [
            CouchGame {
                id: "alpenglow",
                title: "Alpenglow GP",
                raw_title: Some("ALPENGLOW_GP_U"),
                genre: Some("Racing"),
                year: Some(1999),
                developer: Some("Alpine Works"),
                players: Some("1-4P"),
                summary: Some("High-speed mountain circuit racer with 4-player split-screen."),
                detail: Some("USA / EEPROM 16K"),
                disambiguator: None,
                content_hash: "alpenglow-gp-1411",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: true,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: true,
                duplicate_count: 0,
                custom_cover: None,
                has_custom_cover: false,
            },
            CouchGame {
                id: "cinder",
                title: "Cinder Vale",
                raw_title: None,
                genre: Some("Adventure"),
                year: Some(1998),
                developer: Some("Hearth Studio"),
                players: Some("1P"),
                summary: None,
                detail: Some("USA / FlashRAM"),
                disambiguator: None,
                content_hash: "cinder-vale-1411",
                native: NativeStatus::Compiling,
                native_elapsed: Some(Duration::from_secs(11)),
                recent: true,
                available: true,
                launch_route: LaunchRoute::BuildingAndWait,
                favorite: false,
                duplicate_count: 0,
                custom_cover: None,
                has_custom_cover: false,
            },
        ];

        let players = [
            UserProfile {
                id: "default".into(),
                name: "River".into(),
                avatar: ProfileAvatar::BuiltIn {
                    icon: BuiltInAvatar::ControllerPort,
                },
                accent: Accent::Gold,
                created_at_epoch_s: 1,
            },
            UserProfile {
                id: "other".into(),
                name: "Sky".into(),
                avatar: ProfileAvatar::BuiltIn {
                    icon: BuiltInAvatar::Fox,
                },
                accent: Accent::Cobalt,
                created_at_epoch_s: 2,
            },
        ];

        let folders = ["/Users/sample/ROMs/N64", "/Volumes/Retro/Classics"];
        let build_rows = [
            BuildQueueRow {
                id: "alpenglow",
                title: "Alpenglow GP",
                status: NativeStatus::Ready,
                work_label: "Cached native binary",
                pace_label: None,
                trial: BuildTrialUi::Passed {
                    fields: 180,
                    flat: false,
                },
                failure_reason: None,
                time_to_input_label: "0.4s",
                native_readiness_label: "Ready",
                cache_bytes: 18 * 1024 * 1024,
                can_retry: false,
                can_stop: false,
            },
            BuildQueueRow {
                id: "cinder",
                title: "Cinder Vale",
                status: NativeStatus::Compiling,
                work_label: "Compiling block 42/80",
                pace_label: Some("11s elapsed"),
                trial: BuildTrialUi::NotTested,
                failure_reason: None,
                time_to_input_label: "Instant",
                native_readiness_label: "Building",
                cache_bytes: 6 * 1024 * 1024,
                can_retry: false,
                can_stop: true,
            },
        ];

        let cheats = [
            CheatRuleItem {
                label: "Infinite Boost",
                enabled: true,
                line_count: 2,
            },
            CheatRuleItem {
                label: "Unlock All Tracks",
                enabled: false,
                line_count: 1,
            },
        ];

        let bindings = [
            (N64Button::A, "A / South"),
            (N64Button::B, "B / East"),
            (N64Button::Z, "L2 / Trigger"),
            (N64Button::Start, "Start"),
            (N64Button::L, "L1"),
            (N64Button::R, "R1"),
            (N64Button::CUp, "RS Up"),
            (N64Button::CDown, "RS Down"),
            (N64Button::CLeft, "RS Left"),
            (N64Button::CRight, "RS Right"),
        ];

        let room_members = [
            RoomMember {
                id: 0,
                name: "River",
                seat: Some(1),
                game: MemberGame::Ready,
                ping_ms: None,
                me: true,
                chat_muted: false,
                host: true,
                ready: true,
                region: None,
            },
            RoomMember {
                id: 1,
                name: "Sky",
                seat: Some(2),
                game: MemberGame::Ready,
                ping_ms: Some(19),
                me: false,
                chat_muted: false,
                host: false,
                ready: true,
                region: Some("US-East"),
            },
        ];

        for (tag, mode) in [("couch", UiScaleMode::Couch), ("tv", UiScaleMode::Tv)] {
            // 1. Game Options Popover anchored above Launch Dock.
            let home_snap = CouchHomeSnapshot {
                games: &games,
                profiles: &players,
                active_player: Some("default"),
                controller: Some("Wireless Controller"),
                auto_fetch_art: true,
                relay_url: "wss://relay.fn64.app",
                ..CouchHomeSnapshot::default()
            };
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            click_label_home(&mut ui, &home_snap, "Options");
            render_home_png(&format!("01-options-popover-{tag}.png"), &mut ui, &home_snap);

            // 2. Per-Game Settings + Offline Cheats.
            let gs_snap = CouchHomeSnapshot {
                game_settings: Some(GameSettingsModalState {
                    game_id: "alpenglow",
                    title: "Alpenglow GP",
                    raw_title: Some("ALPENGLOW_GP_U"),
                    custom_title: Some("Alpenglow GP"),
                    genre: Some("Racing"),
                    custom_genre: Some("Racing"),
                    rom_sha256: Some("abc123def456"),
                    save_chip: SaveChipChoice::Eeprom16k,
                    detected_save_chip: Some("EEPROM 16K"),
                    save_file_summary: "EEPROM 16K (2 KiB) - Updated 12 min ago",
                    in_room: false,
                    cheats: Some(fn64_ui::couch::OfflineCheatsState {
                        entries: &cheats,
                        status: None,
                        status_is_error: false,
                        restart_required: false,
                        cheats_path: None,
                    }),
                    notice: None,
                    native: fn64_ui::couch::NativeStatus::Ready,
                    engine_unavailable_note: None,
                }),
                ..home_snap.clone()
            };
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            render_home_png(&format!("02-per-game-settings-{tag}.png"), &mut ui, &gs_snap);

            // 3. Settings & Native Build Center.
            let settings_snap = CouchHomeSnapshot {
                home_settings: Some(HomeSettingsUi {
                    volume_percent: 80,
                    deadzone_percent: 13,
                    rumble_enabled: true,
                    default_roms_dir: "/Users/sample/Games",
                    library_folders: &folders,
                    app_version: "0.1.0-dev",
                    engine_summary: "Native AOT + Dynamic Interpreter",
                    ..HomeSettingsUi::default()
                }),
                build_center: Some(BuildCenterUi {
                    automatic: Some(true),
                    play_while_building: Some(true),
                    engine_ready: true,
                    engine_requirement: "Toolchain ready",
                    play_state_label: "1 active build",
                    cache_total_bytes: 24 * 1024 * 1024,
                    cache_entry_count: 2,
                    active_count: 1,
                    rows: &build_rows,
                    native_setup: None,
                }),
                ..home_snap.clone()
            };
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.select_home_tab(HomeTab::Settings);
            render_home_png(
                &format!("03-settings-build-center-{tag}.png"),
                &mut ui,
                &settings_snap,
            );

            // 4. Online Lobby + Create Online Room + Custom Relay expanded.
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.select_home_tab(HomeTab::Multiplayer);
            click_label_home(&mut ui, &home_snap, "+  Create Room");
            click_label_home(&mut ui, &home_snap, "Custom Relay (Advanced)");
            render_home_png(&format!("04-create-room-{tag}.png"), &mut ui, &home_snap);

            // 5. Profile Picker (distinct Icon Close vs labeled destructive Delete).
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            click_label_home(&mut ui, &home_snap, "R");
            render_home_png(&format!("05-profile-picker-{tag}.png"), &mut ui, &home_snap);

            // 6. Esc -> Save States (Active vs Focus separation, narrow equal-height Save/Load).
            let game_snap = GameSnapshot {
                game_title: Some("Alpenglow GP"),
                engine: EngineMode::LocalNativeAot,
                native: NativeStatus::Ready,
                fps: Some(60.0),
                glyph_set: InputGlyphSet::StandardAbxy,
                game_audio: Some(GameAudio {
                    volume_percent: 72,
                    muted: true,
                }),
                visuals: VisualsState {
                    solo_screen_crop: fn64_ui::settings::SoloScreenCrop::QuadP1,
                    ..VisualsState::default()
                },
                save_states: Some(SaveStates {
                    availability: SaveStatesAvailability::Available,
                    active: StateSlot::One,
                    cards: [
                        SlotCardState::Filled {
                            thumbnail: None,
                            relative_time: "2 min ago",
                            absolute_time: "2026-12-31 12:00:00 UTC",
                            play_time: Some("04m 12s"),
                            loadable: true,
                        },
                        SlotCardState::Empty,
                        SlotCardState::Empty,
                        SlotCardState::Empty,
                    ],
                    ..SaveStates::default()
                }),
                controller_studio: Some(ControllerStudioState {
                    selected_port: 1,
                    pad_preview: LivePadPreview {
                        device_name: "Wireless Controller",
                        family: ControllerFamily::StandardAbxy,
                        connected: true,
                        preset: ControllerPreset::ClassicSixButton,
                        raw_stick_x: 0.52,
                        raw_stick_y: -0.22,
                        n64_stick_x: 42,
                        n64_stick_y: -18,
                        buttons_mask: N64Button::A.bit(),
                    },
                    active_preset: ControllerPreset::ClassicSixButton,
                    deadzone_percent: 13,
                    calibration: StickCalibrationUiState::Idle,
                    has_custom_calibration: true,
                    remap_listening: Some(RemapListeningState {
                        button: N64Button::Z,
                        remaining_secs: 4,
                    }),
                    bindings: &bindings,
                    rumble_enabled: true,
                    ptt_key_label: "V",
                    ptt_gamepad_label: "L3",
                    ptt_listening_keyboard: false,
                    ptt_listening_gamepad: false,
                    glyph_set: InputGlyphSet::StandardAbxy,
                }),
                accessories: Some(AccessoriesState {
                    ports: [
                        PortAccessoryStatus {
                            port: 1,
                            device_name: Some("Wireless Controller"),
                            gamepad_connected: true,
                            guest_connected: true,
                            host_haptics: PortHapticCapability::Supported,
                            ..Default::default()
                        },
                        PortAccessoryStatus::default(),
                        PortAccessoryStatus::default(),
                        PortAccessoryStatus::default(),
                    ],
                    active_p1: P1AccessoryChoice::RumblePak,
                    saved_p1: P1AccessoryChoice::RumblePak,
                    ..Default::default()
                }),
                controls: Some(ControlsState {
                    per_game_profile: false,
                    can_use_per_game: true,
                    right_stick_threshold: 0.5,
                    right_stick_hysteresis: 0.1,
                    ptt_key_label: "V",
                    ptt_gamepad_label: "L3",
                    ..Default::default()
                }),
                ..GameSnapshot::default()
            };

            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.open_saves_subview();
            std::thread::sleep(Duration::from_millis(160));
            render_game_png(&format!("06-save-states-{tag}.png"), &mut ui, &game_snap);

            // 7. Esc -> Display with "More Display, Textures & Engine" expanded.
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.set_quick_drawer_open(true);
            std::thread::sleep(Duration::from_millis(160));
            click_label_game(&mut ui, &game_snap, "Display");
            click_label_game(&mut ui, &game_snap, "More Display, Textures & Engine");
            render_game_png(&format!("07-display-more-{tag}.png"), &mut ui, &game_snap);

            // 8. Esc -> Controller Studio (remap listening without reflow + 32x32 deadzone).
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.set_quick_drawer_open(true);
            std::thread::sleep(Duration::from_millis(160));
            click_label_game(&mut ui, &game_snap, "Controls");
            render_game_png(
                &format!("08-controller-studio-{tag}.png"),
                &mut ui,
                &game_snap,
            );

            // 9. Esc -> Audio (muted amber polarity + shared volume slider).
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.set_quick_drawer_open(true);
            std::thread::sleep(Duration::from_millis(160));
            click_label_game(&mut ui, &game_snap, "Audio");
            render_game_png(&format!("09-audio-muted-{tag}.png"), &mut ui, &game_snap);

            // 10. Esc -> Online Room (QUICK_ROOM focus + Solo Screen Crop unclipped + peers).
            let room_game_snap = GameSnapshot {
                in_match: true,
                room: Some(RoomInfo {
                    code: "K7M9P2",
                    is_host: true,
                    game: Some("Alpenglow GP"),
                    phase: RoomPhase::Playing,
                    members: &room_members,
                    ..RoomInfo::default()
                }),
                ..game_snap
            };
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.set_quick_drawer_open(true);
            std::thread::sleep(Duration::from_millis(160));
            click_label_game(&mut ui, &room_game_snap, "Online Room");
            render_game_png(
                &format!("10-online-room-{tag}.png"),
                &mut ui,
                &room_game_snap,
            );
        }
    }

    /// Headless wgpu screenshot verification for Modern Controls UX (Comp B +
    /// Comp C Hybrid: Console Split Inspector + Live Dual-Controller Bridge).
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn render_modern_controls_ux_screenshots() {
        use fn64_ui::couch::profile_picker::{Accent, BuiltInAvatar, ProfileAvatar, UserProfile};
        use fn64_ui::couch::{CouchHomeSnapshot, P1AccessoryChoice, UiScaleMode};
        use fn64_ui::{
            BindingRowData, BuiltInPreset, ControlScope, ControllerProfile,
            ControlsInspectorSnapshot, CustomPresetSummary, InputSnapshot, N64Button,
            PhysicalButton, PortControlsStatus, StickCalibration, UiSnapshot,
        };

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = crate::present::pollster_block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .expect("host graphics adapter for modern controls screenshots");
        let (device, queue) =
            crate::present::pollster_block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("wgpu device");
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let out_dir = std::env::var("UI_SCREENSHOT_OUT_DIR")
            .unwrap_or_else(|_| "/tmp/fn64-controls-screens".to_owned());
        std::fs::create_dir_all(&out_dir).expect("create screenshot output dir");

        let extent = (1280u32, 760u32);
        let players = [UserProfile {
            id: "default".to_owned(),
            name: "Player 1".to_owned(),
            avatar: ProfileAvatar::BuiltIn {
                icon: BuiltInAvatar::ControllerPort,
            },
            accent: Accent::Gold,
            created_at_epoch_s: 0,
        }];
        let custom_presets = [CustomPresetSummary {
            id: "my-layout",
            name: "My layout",
            bind_count: 14,
            subtitle: "Custom layout",
        }];

        let make_modern_bindings = || -> [BindingRowData<'static>; 14] {
            let mut b = std::array::from_fn(|i| BindingRowData::empty(N64Button::ALL[i]));
            b[N64Button::A.index()] = BindingRowData {
                button: N64Button::A,
                key_label: Some("X"),
                pad_button: Some(PhysicalButton::South),
                pad_fallback_label: None,
            };
            b[N64Button::B.index()] = BindingRowData {
                button: N64Button::B,
                key_label: Some("Z"),
                pad_button: Some(PhysicalButton::West),
                pad_fallback_label: None,
            };
            b[N64Button::Start.index()] = BindingRowData {
                button: N64Button::Start,
                key_label: Some("Enter"),
                pad_button: Some(PhysicalButton::Start),
                pad_fallback_label: None,
            };
            b[N64Button::Z.index()] = BindingRowData {
                button: N64Button::Z,
                key_label: Some("LShift"),
                pad_button: Some(PhysicalButton::LeftTrigger),
                pad_fallback_label: None,
            };
            b[N64Button::L.index()] = BindingRowData {
                button: N64Button::L,
                key_label: Some("Q"),
                pad_button: Some(PhysicalButton::LeftBumper),
                pad_fallback_label: None,
            };
            b[N64Button::R.index()] = BindingRowData {
                button: N64Button::R,
                key_label: Some("E"),
                pad_button: Some(PhysicalButton::RightBumper),
                pad_fallback_label: None,
            };
            b[N64Button::CUp.index()] = BindingRowData {
                button: N64Button::CUp,
                key_label: Some("I"),
                pad_button: Some(PhysicalButton::RightStickUp),
                pad_fallback_label: Some("RS Up"),
            };
            b[N64Button::CDown.index()] = BindingRowData {
                button: N64Button::CDown,
                key_label: Some("K"),
                pad_button: Some(PhysicalButton::East),
                pad_fallback_label: None,
            };
            b[N64Button::CLeft.index()] = BindingRowData {
                button: N64Button::CLeft,
                key_label: Some("J"),
                pad_button: Some(PhysicalButton::North),
                pad_fallback_label: None,
            };
            b[N64Button::CRight.index()] = BindingRowData {
                button: N64Button::CRight,
                key_label: Some("L"),
                pad_button: Some(PhysicalButton::RightStickRight),
                pad_fallback_label: Some("RS Rt"),
            };
            b[N64Button::DUp.index()] = BindingRowData {
                button: N64Button::DUp,
                key_label: Some("T"),
                pad_button: Some(PhysicalButton::DPadUp),
                pad_fallback_label: None,
            };
            b[N64Button::DDown.index()] = BindingRowData {
                button: N64Button::DDown,
                key_label: Some("G"),
                pad_button: Some(PhysicalButton::DPadDown),
                pad_fallback_label: None,
            };
            b[N64Button::DLeft.index()] = BindingRowData {
                button: N64Button::DLeft,
                key_label: Some("F"),
                pad_button: Some(PhysicalButton::DPadLeft),
                pad_fallback_label: None,
            };
            b[N64Button::DRight.index()] = BindingRowData {
                button: N64Button::DRight,
                key_label: Some("H"),
                pad_button: Some(PhysicalButton::DPadRight),
                pad_fallback_label: None,
            };
            b
        };

        let render_home_png = |file_name: &str, ui: &mut CouchUi, snap: &CouchHomeSnapshot<'_>| {
            let (width, height) = extent;
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(file_name),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            for _ in 0..4 {
                let frame = ui.run_home(extent, 1.0, snap);
                let prepared =
                    ui.prepare_gpu_frame(&device, &queue, format, frame.full_output, extent);
                let mut encoder = device.create_command_encoder(&Default::default());
                ui.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
                queue.submit(std::iter::once(encoder.finish()));
                ui.finish_gpu_frame(prepared);
            }
            let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
                .expect("readback controls PNG");
            fn64_render_reference::png_dump::write_png(
                &std::path::Path::new(&out_dir).join(file_name),
                width,
                height,
                &rgba,
            )
            .expect("write controls PNG");
        };

        let single_dualsense_ports = [
            PortControlsStatus {
                port: 1,
                connected: true,
                device_name: Some("DualSense Wireless Controller"),
                detected_profile: ControllerProfile::PlayStation,
                effective_profile: ControllerProfile::PlayStation,
                profile_is_auto: true,
                rumble_ready: true,
                guest_motor_active: false,
                test_rumble_active: false,
            },
            PortControlsStatus {
                port: 2,
                ..Default::default()
            },
            PortControlsStatus {
                port: 3,
                ..Default::default()
            },
            PortControlsStatus {
                port: 4,
                ..Default::default()
            },
        ];

        // 1. One Pad Home Controls at default Couch 1.25x scale (1280x760)
        let snap1_inspector = ControlsInspectorSnapshot {
            selected_port: 1,
            ports: single_dualsense_ports,
            scope: ControlScope::Global,
            game_title: None,
            can_use_per_game: false,
            has_game_override: false,
            active_preset_id: BuiltInPreset::Modern.id(),
            global_preset_label: BuiltInPreset::Modern.one_pad_title(),
            custom_presets: &custom_presets,
            bindings: make_modern_bindings(),
            stick_key_labels: [Some("W"), Some("S"), Some("A"), Some("D")],
            raw_stick: (0.0, 0.0),
            n64_stick: (0, 0),
            raw_right_stick: (0.0, 0.0),
            live_n64_buttons: 0,
            live_physical_buttons: 0,
            deadzone: 0.15,
            octagonal_gate: true,
            calibration: StickCalibration::Hidden,
            pak_choice: P1AccessoryChoice::RumblePak,
            pak_active: P1AccessoryChoice::RumblePak,
            pak_restart_required: false,
            pak_locked_reason: None,
            rumble_enabled: true,
            right_stick_threshold_percent: 50,
            status_notice: None,
        };
        let mut ui1 = CouchUi::new();
        ui1.set_ui_scale_mode(UiScaleMode::Couch);
        ui1.set_controls_open(true);
        let home1 = CouchHomeSnapshot {
            profiles: &players,
            active_player: Some("default"),
            controls_inspector: Some(snap1_inspector.clone()),
            glyph_set: InputGlyphSet::ShapeButtons,
            ..CouchHomeSnapshot::default()
        };
        render_home_png("01-one-pad-home-couch-125.png", &mut ui1, &home1);

        // 2. Change a button + live swap preview (L2 <-> R1)
        let mut ui2 = CouchUi::new();
        ui2.set_ui_scale_mode(UiScaleMode::Couch);
        ui2.set_controls_open(true);
        {
            let st = ui2.controls_state_mut();
            st.screen = fn64_ui::OnePadScreen::ChangeButton;
            st.selected_physical = Some(PhysicalButton::LeftTrigger);
            st.preview_target = Some(Some(N64Button::R));
        }
        render_home_png("02-one-pad-change-button-swap.png", &mut ui2, &home1);

        // 3. Stick and pak sub-screen with large octagonal gate (in-game context showing Pak)
        let mut snap3_inspector = snap1_inspector.clone();
        snap3_inspector.can_use_per_game = true;
        snap3_inspector.game_title = Some("Alpenglow GP");
        snap3_inspector.raw_stick = (0.58, 0.62);
        snap3_inspector.n64_stick = (46, 50);
        let mut ui3 = CouchUi::new();
        ui3.set_ui_scale_mode(UiScaleMode::Couch);
        ui3.set_controls_open(true);
        ui3.controls_state_mut().screen = fn64_ui::OnePadScreen::StickAndPak;
        let home3 = CouchHomeSnapshot {
            profiles: &players,
            active_player: Some("default"),
            controls_inspector: Some(snap3_inspector),
            glyph_set: InputGlyphSet::ShapeButtons,
            ..CouchHomeSnapshot::default()
        };
        render_home_png("03-one-pad-stick-and-pak.png", &mut ui3, &home3);

        // 5. Keyboard mode at Couch 1.25x (1280x760) proving Enter & `/` never clip
        let kb_inspector = ControlsInspectorSnapshot {
            selected_port: 1,
            ports: [
                PortControlsStatus {
                    port: 1,
                    connected: false,
                    device_name: None,
                    detected_profile: ControllerProfile::Keyboard,
                    effective_profile: ControllerProfile::Keyboard,
                    profile_is_auto: true,
                    rumble_ready: false,
                    guest_motor_active: false,
                    test_rumble_active: false,
                },
                PortControlsStatus {
                    port: 2,
                    ..Default::default()
                },
                PortControlsStatus {
                    port: 3,
                    ..Default::default()
                },
                PortControlsStatus {
                    port: 4,
                    ..Default::default()
                },
            ],
            scope: ControlScope::Global,
            game_title: None,
            can_use_per_game: false,
            has_game_override: false,
            active_preset_id: BuiltInPreset::Modern.id(),
            global_preset_label: BuiltInPreset::Modern.one_pad_title(),
            custom_presets: &[],
            bindings: make_modern_bindings(),
            stick_key_labels: [Some("W"), Some("S"), Some("A"), Some("D")],
            raw_stick: (0.0, 0.0),
            n64_stick: (0, 0),
            raw_right_stick: (0.0, 0.0),
            live_n64_buttons: 0,
            live_physical_buttons: 0,
            deadzone: 0.15,
            octagonal_gate: true,
            calibration: StickCalibration::Hidden,
            pak_choice: P1AccessoryChoice::RumblePak,
            pak_active: P1AccessoryChoice::RumblePak,
            pak_restart_required: false,
            pak_locked_reason: None,
            rumble_enabled: true,
            right_stick_threshold_percent: 50,
            status_notice: None,
        };
        let mut ui5 = CouchUi::new();
        ui5.set_ui_scale_mode(UiScaleMode::Couch);
        ui5.set_controls_open(true);
        let home5 = CouchHomeSnapshot {
            profiles: &players,
            active_player: Some("default"),
            controls_inspector: Some(kb_inspector),
            glyph_set: InputGlyphSet::KeyboardMouse,
            ..CouchHomeSnapshot::default()
        };
        render_home_png("05-one-pad-keyboard-couch-125.png", &mut ui5, &home5);

        // 4. In-game Side Rail pause overlay (1280x760) over a scenic backdrop
        let snap4_inspector = ControlsInspectorSnapshot {
            selected_port: 1,
            ports: single_dualsense_ports,
            scope: ControlScope::PerGame,
            game_title: Some("Alpenglow GP"),
            can_use_per_game: true,
            has_game_override: false,
            active_preset_id: BuiltInPreset::Modern.id(),
            global_preset_label: BuiltInPreset::Modern.one_pad_title(),
            custom_presets: &custom_presets,
            bindings: make_modern_bindings(),
            stick_key_labels: [Some("W"), Some("S"), Some("A"), Some("D")],
            raw_stick: (0.0, 0.0),
            n64_stick: (0, 0),
            raw_right_stick: (0.0, 0.0),
            live_n64_buttons: 0,
            live_physical_buttons: 0,
            deadzone: 0.15,
            octagonal_gate: true,
            calibration: StickCalibration::Hidden,
            pak_choice: P1AccessoryChoice::RumblePak,
            pak_active: P1AccessoryChoice::RumblePak,
            pak_restart_required: false,
            pak_locked_reason: None,
            rumble_enabled: true,
            right_stick_threshold_percent: 50,
            status_notice: None,
        };
        let mut overlay = fn64_ui::Overlay::new();
        overlay.open = true;
        overlay.before_game = false;
        let overlay_snap = UiSnapshot {
            input: InputSnapshot {
                active_pad_name: Some("DualSense Wireless Controller"),
                deadzone: 0.15,
                inspector: Some(snap4_inspector),
                ..InputSnapshot::default()
            },
            ..UiSnapshot::default()
        };
        let (width, height) = extent;
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("side-rail-ingame"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        // Paint a pleasant twilight gameplay gradient into the paused game area
        // so the right-docked Side Rail's contrast and boundary are unmistakable.
        let mut bg_rgba = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            let fy = y as f32 / height as f32;
            for x in 0..width {
                let fx = x as f32 / width as f32;
                let (r, g, b) = if fy < 0.56 {
                    // Twilight sky gradient (indigo -> warm dusk violet)
                    let t = fy / 0.56;
                    (
                        (26.0 + t * 92.0) as u8,
                        (24.0 + t * 50.0) as u8,
                        (68.0 + t * 42.0) as u8,
                    )
                } else {
                    // Road & valley floor
                    let road_center = 0.34;
                    let half_road = 0.03 + (fy - 0.56) * 0.42;
                    if (fx - road_center).abs() < half_road {
                        (38u8, 42u8, 56u8)
                    } else {
                        (24u8, 34u8, 42u8)
                    }
                };
                let idx = ((y * width + x) * 4) as usize;
                bg_rgba[idx] = r;
                bg_rgba[idx + 1] = g;
                bg_rgba[idx + 2] = b;
                bg_rgba[idx + 3] = 255;
            }
        }
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        for _ in 0..4 {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &bg_rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            let frame = overlay.run_frame(extent, 1.0, &overlay_snap);
            let prepared =
                overlay.prepare_gpu_frame(&device, &queue, format, frame.full_output, extent);
            let mut encoder = device.create_command_encoder(&Default::default());
            overlay.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
            queue.submit(std::iter::once(encoder.finish()));
            overlay.finish_gpu_frame(prepared);
        }
        let rgba = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
            .expect("readback side rail PNG");
        fn64_render_reference::png_dump::write_png(
            &std::path::Path::new(&out_dir).join("04-side-rail-ingame-pause.png"),
            width,
            height,
            &rgba,
        )
        .expect("write side rail PNG");

        // 6. Side Rail with a 45-char game title + "Keep this layout?" proving zero overflow
        let snap6_inspector = ControlsInspectorSnapshot {
            selected_port: 1,
            ports: single_dualsense_ports,
            scope: ControlScope::PerGame,
            game_title: Some("Super Alpenglow Championship Touring Edition"),
            can_use_per_game: true,
            has_game_override: true,
            active_preset_id: BuiltInPreset::DualStickShooter.id(),
            global_preset_label: BuiltInPreset::Modern.one_pad_title(),
            custom_presets: &custom_presets,
            bindings: make_modern_bindings(),
            stick_key_labels: [Some("W"), Some("S"), Some("A"), Some("D")],
            raw_stick: (0.0, 0.0),
            n64_stick: (0, 0),
            raw_right_stick: (0.0, 0.0),
            live_n64_buttons: 0,
            live_physical_buttons: 0,
            deadzone: 0.15,
            octagonal_gate: true,
            calibration: StickCalibration::Hidden,
            pak_choice: P1AccessoryChoice::RumblePak,
            pak_active: P1AccessoryChoice::RumblePak,
            pak_restart_required: false,
            pak_locked_reason: None,
            rumble_enabled: true,
            right_stick_threshold_percent: 50,
            status_notice: None,
        };
        let mut overlay6 = fn64_ui::Overlay::new();
        overlay6.open = true;
        overlay6.before_game = false;
        {
            let st = overlay6.controls_state_mut();
            st.screen = fn64_ui::OnePadScreen::KeepLayout;
            st.draft_dirty = true;
            st.draft_summary = Some("You swapped L2 and R1.".to_owned());
            st.changed_physicals_mask =
                PhysicalButton::LeftTrigger.bit() | PhysicalButton::RightBumper.bit();
        }
        let overlay6_snap = UiSnapshot {
            input: InputSnapshot {
                active_pad_name: Some("DualSense Wireless Controller"),
                deadzone: 0.15,
                inspector: Some(snap6_inspector),
                ..InputSnapshot::default()
            },
            ..UiSnapshot::default()
        };
        for _ in 0..4 {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &bg_rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            let frame = overlay6.run_frame(extent, 1.0, &overlay6_snap);
            let prepared =
                overlay6.prepare_gpu_frame(&device, &queue, format, frame.full_output, extent);
            let mut encoder = device.create_command_encoder(&Default::default());
            overlay6.encode_gpu_frame(&device, &queue, &mut encoder, &view, &prepared);
            queue.submit(std::iter::once(encoder.finish()));
            overlay6.finish_gpu_frame(prepared);
        }
        let rgba6 = crate::present::read_texture_rgba8(&device, &queue, &tex, width, height)
            .expect("readback side rail long-title PNG");
        fn64_render_reference::png_dump::write_png(
            &std::path::Path::new(&out_dir).join("06-side-rail-long-title.png"),
            width,
            height,
            &rgba6,
        )
        .expect("write side rail long-title PNG");
    }
}

//! [`CouchUi`]: input, frame, and paint state for all Couch views
//! (FTUE, Home Library, Join Modal, 4P Online Room, `Tab` Docked Drawer,
//! and Floating `F1` Quick Drawer with all sub-views).

use std::path::{Path, PathBuf};
use std::time::Instant;

use egui::{Pos2, Rect, Vec2};

use super::drawer::{draw_quick_drawer, DrawerState, QuickSubview};
use super::focus::{
    FocusDirection, FocusGraph, FocusInputMode, FocusViewScope, FocusZone, FocusZoneId, ZoneLayout,
    SCROLL_INTO_VIEW_MARGIN_PT,
};
use super::ftue::FtueViewState;
use super::home::{draw_home, filtered_indices, resolve_selection, HomeState};
use super::layout::{compute_command_rail_rect, ViewportRect};
use super::model::{
    CouchCommand, CouchHomeSnapshot, DrawerTab, GameSnapshot, HomeTab, InputGlyphSet, Toast,
};
use super::theme::{apply_couch_theme, UiScaleMode};
use super::widgets::draw_toast;
use crate::model::GamepadNavEvent;
use crate::overlay::Overlay;

#[cfg(feature = "wgpu-renderer")]
use crate::overlay::PreparedOverlayPaint;

/// ROM filename extensions accepted by drag-and-drop, case-insensitively.
pub const RAW_ROM_EXTENSIONS: [&str; 3] = ["z64", "n64", "v64"];
/// Candidate extensions. Archives require validation before display.
pub const ROM_EXTENSIONS: [&str; 4] = ["z64", "n64", "v64", "zip"];

/// Top bar and bottom couch bar heights in `home.rs`, used to bound modal
/// body focus harvesting without touching Home's layout module.
const HOME_TOP_BAR_PT: f32 = 56.0;
const HOME_COUCH_BAR_PT: f32 = 58.0;

const QUICK_SUBVIEWS: [QuickSubview; 7] = [
    QuickSubview::Root,
    QuickSubview::SaveStates,
    QuickSubview::Display,
    QuickSubview::Audio,
    QuickSubview::Controls,
    QuickSubview::Cheats,
    QuickSubview::OnlineRoom,
];

/// Output of one Couch frame.
pub struct CouchFrame {
    pub full_output: egui::FullOutput,
    pub commands: Vec<CouchCommand>,
    pub needs_immediate_repaint: bool,
    /// Scheduled delayed repaint requested by egui (for example live build
    /// queue elapsed timers and progress updates), if finite and non-zero.
    pub repaint_after: Option<std::time::Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Home,
    Game,
}

/// Host-neutral state for the home view, FTUE, Join Modal,
/// `Tab` docked drawer, and Floating `F1` Quick Drawer.
pub struct CouchUi {
    profile: Option<super::profile_picker::ProfilePickerState>,
    /// A private [`Overlay`] supplies the egui context and GPU pipeline,
    /// including font-texture replay across surface format changes.
    painter: Overlay,
    view: View,
    scale_mode: UiScaleMode,
    home: HomeState,
    ftue_view: FtueViewState,
    drawer: DrawerState,
    focus: FocusGraph,
    /// Remembered focusable widget id preserved across pointer-mode suppression
    /// and pointer hover so resuming directional input never snaps back to top.
    saved_focus_anchor: Option<egui::Id>,
    /// True when [`FocusGraph`] directly chose a focus target that must be
    /// applied to `egui::Memory` on the next sync.
    focus_nav_sync_pending: bool,
    /// Single active glyph family reflecting the last-touched input device.
    active_glyph_set: InputGlyphSet,
    /// Most recent gamepad glyph family advertised by the host or caller.
    last_gamepad_glyph_set: Option<InputGlyphSet>,
    /// Last glyph set received in a host snapshot, to detect host-side switches.
    last_host_glyph_set: Option<InputGlyphSet>,
    /// `Tab` docked side drawer (for side-by-side online room chat).
    drawer_open: bool,
    /// `F1` floating Quick Drawer (coexists cleanly with `Tab`).
    quick_drawer_open: bool,
    /// Last painted bounds in logical points for pointer hit-testing.
    last_docked_rect: Option<Rect>,
    last_quick_rect: Option<Rect>,
    /// Cached foreground Join Modal layer id for strict modal focus harvesting.
    last_join_modal_layer: Option<egui::LayerId>,
    /// Cached foreground Free Games Modal layer id for strict modal focus harvesting.
    last_free_games_layer: Option<egui::LayerId>,
    ptt_held: bool,
    pad_activate_held: bool,
    /// Visible (filtered) game ids and availability from the last home frame,
    /// for gamepad navigation.
    visible_games: Vec<(String, bool)>,
    /// Last home frame showed a [`super::LaunchCard`], not the tabs.
    launching: bool,
    /// Last home frame showed the 3-step FTUE onboarding screen.
    ftue_active: bool,
    /// Last home frame showed the Frictionless Join Room modal.
    join_modal_open: bool,
    /// Last home frame showed the Free Open-Source Games modal.
    free_games_modal_open: bool,
    /// Last home frame showed the pre-launch mod profile preview card.
    mod_preview_open: bool,
    /// Last home frame showed the per-game Saves, Save Chip, and Cheats panel.
    game_settings_open: bool,
    /// Last home frame had an active online room lobby.
    in_room_lobby: bool,
    /// Last in-game frame had an active online room.
    in_game_room: bool,
    /// Ephemeral inline Quick-Chat composer state during active play.
    quick_chat_open: bool,
    quick_chat_input: String,
    quick_chat_focus_next: bool,
    #[allow(dead_code)]
    last_quick_chat_rect: Option<Rect>,
    /// Effective unbound keyboard shortcut that opens in-game Quick Chat (`None`
    /// when suppressed because the key is bound to an N64 control).
    #[cfg(feature = "winit")]
    quick_chat_key: Option<winit::keyboard::KeyCode>,
    events: Vec<egui::Event>,
    pending: Vec<CouchCommand>,
    hovering_file: bool,
    notice: Option<String>,
    started: Instant,
    #[cfg(feature = "winit")]
    winit_input: crate::winit_input::WinitInputTranslator,
    #[cfg(feature = "winit")]
    cursor: Option<Pos2>,
}

impl Default for CouchUi {
    fn default() -> Self {
        Self::new()
    }
}

impl CouchUi {
    pub fn new() -> Self {
        let painter = Overlay::new();
        apply_couch_theme(painter.context());
        Self {
            painter,
            view: View::Home,
            scale_mode: UiScaleMode::default(),
            home: HomeState::default(),
            ftue_view: FtueViewState::default(),
            drawer: DrawerState::default(),
            focus: FocusGraph::new(),
            saved_focus_anchor: None,
            focus_nav_sync_pending: false,
            active_glyph_set: InputGlyphSet::KeyboardMouse,
            last_gamepad_glyph_set: None,
            last_host_glyph_set: None,
            drawer_open: false,
            quick_drawer_open: false,
            last_docked_rect: None,
            last_quick_rect: None,
            last_join_modal_layer: None,
            last_free_games_layer: None,
            ptt_held: false,
            pad_activate_held: false,
            visible_games: Vec::new(),
            launching: false,
            profile: None,
            ftue_active: false,
            join_modal_open: false,
            free_games_modal_open: false,
            mod_preview_open: false,
            game_settings_open: false,
            in_room_lobby: false,
            in_game_room: false,
            quick_chat_open: false,
            quick_chat_input: String::new(),
            quick_chat_focus_next: false,
            last_quick_chat_rect: None,
            #[cfg(feature = "winit")]
            quick_chat_key: Some(winit::keyboard::KeyCode::Slash),
            events: Vec::new(),
            pending: Vec::new(),
            hovering_file: false,
            notice: None,
            started: Instant::now(),
            #[cfg(feature = "winit")]
            winit_input: crate::winit_input::WinitInputTranslator::new(),
            #[cfg(feature = "winit")]
            cursor: None,
        }
    }

    pub fn preview_photo(&mut self) {
        if let Some(profile) = &mut self.profile {
            profile.photo_selected();
        }
    }

    pub fn context(&self) -> &egui::Context {
        self.painter.context()
    }

    pub fn focus_graph(&self) -> &FocusGraph {
        &self.focus
    }

    pub fn focus_graph_mut(&mut self) -> &mut FocusGraph {
        &mut self.focus
    }

    /// Single active input glyph set based on the last-touched input device.
    pub fn active_glyph_set(&self) -> InputGlyphSet {
        self.active_glyph_set
    }

    /// Explicitly update the active input glyph set (for host synchronization
    /// or controller hotplug detection).
    pub fn set_active_glyph_set(&mut self, glyph_set: InputGlyphSet) {
        self.active_glyph_set = glyph_set;
        if glyph_set.is_gamepad() {
            self.last_gamepad_glyph_set = Some(glyph_set);
        }
    }

    /// Current pointer vs directional focus handoff mode.
    pub fn focus_input_mode(&self) -> FocusInputMode {
        self.focus.input_mode()
    }

    /// True when directional navigation owns focus and focus rings should be visible.
    pub fn is_focus_ring_visible(&self) -> bool {
        self.focus.input_mode() == FocusInputMode::Directional
    }

    pub fn ftue_active(&self) -> bool {
        self.ftue_active
    }

    pub fn join_modal_open(&self) -> bool {
        self.join_modal_open
    }

    pub fn free_games_modal_open(&self) -> bool {
        self.free_games_modal_open
    }

    pub fn in_quick_subview(&self) -> bool {
        self.quick_drawer_open && self.drawer.quick_subview != QuickSubview::Root
    }

    /// Set the effective unbound keyboard shortcut that opens in-game Quick Chat.
    /// Pass `None` when the shortcut is bound to an N64 control and must not fire.
    #[cfg(feature = "winit")]
    pub fn set_quick_chat_key(&mut self, key: Option<winit::keyboard::KeyCode>) {
        self.quick_chat_key = key;
    }

    #[cfg(feature = "winit")]
    pub(crate) fn try_open_quick_chat_key(
        &mut self,
        code: winit::keyboard::KeyCode,
        pressed: bool,
        repeat: bool,
        mods: egui::Modifiers,
    ) -> bool {
        let no_mods = !mods.command && !mods.ctrl && !mods.alt && !mods.shift;
        if self.view == View::Game
            && !self.quick_chat_open
            && !self.wants_keyboard_input()
            && pressed
            && !repeat
            && no_mods
            && self.in_game_room
            && self.quick_chat_key == Some(code)
        {
            self.quick_chat_open = true;
            self.quick_chat_focus_next = true;
            return true;
        }
        false
    }

    #[cfg(any(test, feature = "winit"))]
    pub(crate) fn pointer_press_consumed_by_overlay(&self, pos: Option<Pos2>) -> bool {
        let over_docked = self.view == View::Game
            && self.drawer_open
            && pos
                .zip(self.last_docked_rect)
                .is_some_and(|(cursor, rect)| rect.contains(cursor));
        let over_quick = self.view == View::Game
            && self.quick_drawer_open
            && pos
                .zip(self.last_quick_rect)
                .is_some_and(|(cursor, rect)| rect.contains(cursor));
        let over_quick_chat = self.view == View::Game
            && self.quick_chat_open
            && (pos
                .zip(self.last_quick_chat_rect)
                .is_some_and(|(cursor, rect)| rect.contains(cursor))
                || self.context().egui_wants_pointer_input());
        over_docked || over_quick || over_quick_chat
    }

    /// True whenever an interactive Couch screen, modal, Quick Drawer, or
    /// focused text field owns user input and must block gameplay passthrough.
    pub fn ui_owns_input(&self) -> bool {
        self.view == View::Home
            || self.quick_drawer_open
            || self.quick_chat_open
            || self.ftue_active
            || self.join_modal_open
            || self.free_games_modal_open
            || self.mod_preview_open
            || self.game_settings_open
            || self.home.build_queue_open
            || self.wants_keyboard_input()
            || self.focus.trap_guard().is_editing()
    }

    pub fn ui_scale_mode(&self) -> UiScaleMode {
        self.scale_mode
    }

    pub fn set_ui_scale_mode(&mut self, mode: UiScaleMode) {
        self.scale_mode = mode;
    }

    pub fn home_tab(&self) -> HomeTab {
        self.home.tab
    }

    pub fn select_home_tab(&mut self, tab: HomeTab) {
        self.home.build_queue_open = false;
        self.home.controls_open = false;
        self.home.controls_capture = None;
        if self.home.tab != tab {
            self.home.tab = tab;
            self.release_focus();
            self.sync_home_scope();
        }
    }

    pub fn controls_open(&self) -> bool {
        self.home.controls_open
    }

    pub fn controls_capture(&self) -> Option<crate::model::Capture> {
        self.home.controls_capture
    }

    /// True when the One Pad screen is waiting for a raw physical controller
    /// button press (either Phase A of "Change a button" or an armed capture).
    pub fn controls_wants_raw_input(&self) -> bool {
        self.home.controls_open
            && (self.home.controls_capture.is_some()
                || self.home.controls_state.awaiting_physical_button())
    }

    /// Feed a pressed physical gamepad button into One Pad's "Change a button"
    /// screen when waiting for button selection. Returns `true` if consumed.
    pub fn select_controls_physical_button(&mut self, button: crate::controls::PhysicalButton) -> bool {
        if self.home.controls_open && self.home.controls_state.awaiting_physical_button() {
            self.home.controls_state.select_physical_button(button);
            self.release_focus();
            self.focus_nav_sync_pending = true;
            return true;
        }
        false
    }

    /// Cancel Phase A of "Change a button" back to Main (triggered by Circle/Back).
    pub fn cancel_controls_physical_pick(&mut self) -> bool {
        if self.home.controls_open && self.home.controls_state.awaiting_physical_button() {
            self.home.controls_state.screen = crate::controls::OnePadScreen::Main;
            self.home.controls_state.request_initial_focus = true;
            self.release_focus();
            self.focus_nav_sync_pending = true;
            return true;
        }
        false
    }

    pub fn set_controls_open(&mut self, open: bool) {
        if self.home.controls_open != open {
            self.home.controls_open = open;
            if !open {
                self.home.controls_capture = None;
                self.home.controls_state.clear_draft();
                self.home.controls_state.reset_subscreen();
            } else {
                self.home.controls_state.request_initial_focus = true;
            }
            self.release_focus();
            if open {
                self.focus_nav_sync_pending = true;
            }
            self.sync_home_scope();
        }
    }

    pub fn set_controls_capture(&mut self, capture: Option<crate::model::Capture>) {
        self.home.controls_capture = capture;
    }

    pub fn controls_state_mut(&mut self) -> &mut crate::controls::ControlsInspectorState {
        &mut self.home.controls_state
    }

    pub fn build_queue_open(&self) -> bool {
        self.home.build_queue_open
    }

    pub fn set_build_queue_open(&mut self, open: bool) {
        if self.home.build_queue_open != open {
            self.home.build_queue_open = open;
            self.release_focus();
            if open {
                self.focus_nav_sync_pending = true;
            }
            self.sync_home_scope();
        }
    }

    pub fn set_home_options_open(&mut self, open: bool) {
        self.home.options_open = open;
    }

    pub fn drawer_tab(&self) -> DrawerTab {
        self.drawer.tab
    }

    pub fn select_drawer_tab(&mut self, tab: DrawerTab) {
        if self.drawer.tab != tab {
            self.drawer.tab = tab;
            self.release_focus();
        }
        if self.quick_drawer_open {
            let subview = match tab {
                DrawerTab::Couch => QuickSubview::OnlineRoom,
                DrawerTab::Saves => QuickSubview::SaveStates,
                DrawerTab::VisualsAndMods | DrawerTab::Export => QuickSubview::Display,
            };
            self.drawer.open_subview(subview);
            self.focus
                .replace_top_scope(FocusViewScope::QuickDrawerSubview(quick_subview_index(
                    subview,
                )));
        }
    }

    /// Always `false`: the overlapping docked 4-tab drawer has been retired in
    /// favor of the overlaid right-edge Command Rail (zero viewport resize).
    pub fn drawer_open(&self) -> bool {
        self.drawer_open
    }

    /// Whether the overlaid right-edge `Esc` Command Rail is currently open.
    pub fn quick_drawer_open(&self) -> bool {
        self.quick_drawer_open
    }

    /// Open or close the overlaid right-edge `Esc` Command Rail.
    pub fn set_quick_drawer_open(&mut self, open: bool) {
        if self.quick_drawer_open == open {
            return;
        }
        self.quick_drawer_open = open;
        if open {
            if self.view == View::Game && self.focus.active_scope().is_none() {
                self.focus
                    .transition_to_scope(FocusViewScope::DockedDrawer);
            }
            self.drawer.on_quick_opened();
            self.saved_focus_anchor = None;
            self.focus.push_modal_scope(FocusViewScope::QuickDrawerRoot);
        } else {
            self.last_quick_rect = None;
            self.release_focus();
            self.focus.pop_modal_scope();
            self.saved_focus_anchor = self.focus.active_control();
            self.release_push_to_talk();
        }
    }

    pub fn toggle_quick_drawer(&mut self) {
        self.set_quick_drawer_open(!self.quick_drawer_open);
    }

    fn open_command_rail_subview(&mut self, subview: QuickSubview) {
        let was_open = self.quick_drawer_open;
        self.quick_drawer_open = true;
        if self.view == View::Game && self.focus.active_scope().is_none() {
            self.focus
                .transition_to_scope(FocusViewScope::DockedDrawer);
        }
        self.release_focus();
        self.drawer.open_subview(subview);
        let scope = if subview == QuickSubview::Root {
            FocusViewScope::QuickDrawerRoot
        } else {
            FocusViewScope::QuickDrawerSubview(quick_subview_index(subview))
        };
        if was_open {
            self.focus.replace_top_scope(scope);
        } else {
            self.focus.push_modal_scope(scope);
        }
    }

    /// Open the overlaid Command Rail directly to the Save States sub-panel.
    pub fn open_saves_subview(&mut self) {
        self.open_command_rail_subview(QuickSubview::SaveStates);
    }

    /// Open the overlaid Command Rail directly to the Display sub-panel.
    pub fn open_display_subview(&mut self) {
        self.open_command_rail_subview(QuickSubview::Display);
    }

    /// Open the overlaid Command Rail directly to the Controls sub-panel.
    pub fn open_controls_subview(&mut self) {
        self.open_command_rail_subview(QuickSubview::Controls);
    }

    /// Open the overlaid Command Rail directly to the Online Room sub-panel.
    pub fn open_online_room_subview(&mut self) {
        self.open_command_rail_subview(QuickSubview::OnlineRoom);
    }

    /// True when the Quick Drawer is drilled into the Mods & Textures sub-view.
    pub fn quick_subview_wants_textures(&self) -> bool {
        self.quick_drawer_open && self.drawer.quick_wants_textures()
    }

    /// True when the Quick Drawer is drilled into the full Save Manager sub-view.
    pub fn quick_subview_wants_live_preview(&self) -> bool {
        self.quick_drawer_open && self.drawer.quick_wants_live_preview()
    }

    /// Number of save-card / live-preview thumbnail textures uploaded so far.
    pub fn thumbnail_uploads(&self) -> u64 {
        self.drawer.save_cards.texture_uploads()
    }

    /// Focus the shelf on the game with this id; `false` if it is not visible.
    pub fn select_game(&mut self, id: &str) -> bool {
        let Some(index) = self
            .visible_games
            .iter()
            .position(|(known, _)| known == id)
        else {
            return false;
        };
        self.home.selected = index;
        self.home.preferred_id = Some(id.to_owned());
        self.home.active_id = Some(id.to_owned());
        self.home.reveal_selected = true;
        true
    }

    pub fn selected_game_id(&self) -> Option<&str> {
        self.visible_games
            .get(self.home.selected)
            .map(|(id, _)| id.as_str())
    }

    pub fn search_query(&self) -> &str {
        &self.home.search_query
    }

    pub fn set_search_query(&mut self, query: impl Into<String>) {
        self.home.search_query = query.into();
    }

    pub fn recent_only(&self) -> bool {
        self.home.recent_only
    }

    pub fn set_recent_only(&mut self, recent_only: bool) {
        self.home.recent_only = recent_only;
    }

    /// Prefill the name shown to other room members.
    pub fn set_player_name(&mut self, name: &str) {
        self.home.player_name = name.to_owned();
    }

    /// Prefill the WebSocket relay URL shown in the Multiplayer tab.
    pub fn set_relay_url(&mut self, url: &str) {
        self.home.relay_url = url.to_owned();
    }

    /// Prefill the room code or `fn64://room/...` invite link in the Join field.
    pub fn set_join_code(&mut self, code: &str) {
        self.home.join_code = code.to_owned();
        self.home.join_modal.input = code.to_owned();
        self.home.join_modal.last_preflight_input = code.trim().to_owned();
    }

    /// Compatibility shim: opens or closes the unified overlaid Command Rail
    /// without resizing the gameplay viewport.
    pub fn set_drawer_open(&mut self, open: bool) {
        self.drawer_open = false;
        let was_open = self.quick_drawer_open;
        self.set_quick_drawer_open(open);
        if was_open != open {
            self.pending.push(CouchCommand::SetDrawerOpen(open));
        }
    }

    pub fn toggle_drawer(&mut self) {
        self.set_drawer_open(!self.quick_drawer_open);
    }

    /// Whether the ephemeral press-`T` in-game Quick-Chat composer is open.
    pub fn quick_chat_open(&self) -> bool {
        self.quick_chat_open
    }

    /// True while a text field or ephemeral press-`T` Quick-Chat composer has
    /// focus; keyboard key-presses must not reach the game (while key-releases
    /// still pass so held N64 buttons never stick).
    pub fn wants_keyboard_input(&self) -> bool {
        self.quick_chat_open
            || self.context().text_edit_focused()
            || self.focus.trap_guard().is_editing()
    }

    /// Queue a raw `egui::Event` (non-winit hosts, paste support, tests).
    pub fn push_event(&mut self, event: egui::Event) {
        match &event {
            egui::Event::PointerMoved(pos) => {
                self.note_pointer_handoff(*pos);
            }
            egui::Event::PointerButton {
                pos, pressed: true, ..
            } => {
                self.active_glyph_set = InputGlyphSet::KeyboardMouse;
                let _ = self.focus.on_pointer_motion(*pos);
            }
            egui::Event::Key { pressed: true, .. } | egui::Event::Text(_) => {
                self.active_glyph_set = InputGlyphSet::KeyboardMouse;
            }
            _ => {}
        }
        self.events.push(event);
    }

    fn note_pointer_handoff(&mut self, pos: Pos2) {
        if self.focus.on_pointer_motion(pos) {
            self.active_glyph_set = InputGlyphSet::KeyboardMouse;
            if !self.wants_keyboard_input() {
                if let Some(focused) = self.context().memory(|m| m.focused()) {
                    self.saved_focus_anchor = Some(focused);
                }
                // Suppress stale visual focus ring in pointer mode WITHOUT
                // clearing FocusGraph's remembered active_control or anchor.
                self.focus.sync_egui_focus(self.context());
            }
        }
    }

    fn sync_host_glyph_set(&mut self, host_glyph_set: InputGlyphSet) {
        if host_glyph_set.is_gamepad() {
            self.last_gamepad_glyph_set = Some(host_glyph_set);
        }
        if self.last_host_glyph_set != Some(host_glyph_set) {
            self.last_host_glyph_set = Some(host_glyph_set);
            self.active_glyph_set = host_glyph_set;
        }
    }

    fn sync_home_scope(&mut self) {
        if self.free_games_modal_open {
            self.focus.push_modal_scope(FocusViewScope::FreeGamesModal);
            return;
        }
        if self.focus.active_scope() == Some(FocusViewScope::FreeGamesModal) {
            self.focus.pop_modal_scope();
        }
        if self.join_modal_open {
            self.focus.push_modal_scope(FocusViewScope::JoinModal);
            return;
        }
        if self.focus.active_scope() == Some(FocusViewScope::JoinModal) {
            self.focus.pop_modal_scope();
        }
        let scope = if self.launching {
            FocusViewScope::HomeLaunch
        } else if self.ftue_active {
            FocusViewScope::Ftue
        } else if self.mod_preview_open {
            FocusViewScope::HomeModPreview
        } else if self.home.build_queue_open {
            FocusViewScope::HomeBuildQueue
        } else if self.home.tab == HomeTab::Multiplayer && self.in_room_lobby {
            FocusViewScope::HomeRoomLobby
        } else {
            match self.home.tab {
                HomeTab::Library => FocusViewScope::HomeLibrary,
                HomeTab::Multiplayer => FocusViewScope::HomeMultiplayer,
                HomeTab::Settings => FocusViewScope::HomeSettings,
                HomeTab::AddRom => FocusViewScope::HomeAddRom,
            }
        };
        let prev = self.focus.active_scope();
        self.focus.transition_to_scope(scope);
        if prev != Some(scope) {
            self.saved_focus_anchor = None;
            if scope == FocusViewScope::HomeLaunch {
                self.release_focus();
            }
        }
    }

    fn release_focus(&mut self) {
        self.saved_focus_anchor = None;
        self.focus_nav_sync_pending = false;
        self.focus.trap_guard_mut().clear();
        self.context().memory_mut(|memory| {
            if let Some(id) = memory.focused() {
                memory.surrender_focus(id);
            }
        });
    }

    /// The navigation event is a tap. Bind a physical hold only to the
    /// widget focused at press time, never one reached while still holding.
    pub fn sync_gamepad_ptt(&mut self, held: bool) -> bool {
        if self.pad_activate_held == held {
            return false;
        }
        self.pad_activate_held = held;
        let target = self.context().memory(|m| m.focused()).filter(|_| held);
        self.context()
            .data_mut(|d| d.insert_temp(super::room::pad_talk_id(), target));
        true
    }

    fn release_push_to_talk(&mut self) {
        self.context()
            .data_mut(|d| d.remove::<Option<egui::Id>>(super::room::pad_talk_id()));
        if std::mem::take(&mut self.ptt_held) {
            self.pending.push(CouchCommand::SetPushToTalk(false));
        }
    }

    fn push_key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        for pressed in [true, false] {
            self.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers,
            });
        }
    }

    /// A file is being dragged over the window.
    pub fn file_hovered(&mut self) {
        self.hovering_file = true;
    }

    pub fn file_hover_cancelled(&mut self) {
        self.hovering_file = false;
    }

    /// A file was dropped. Returns whether it was turned into a command.
    pub fn file_dropped(&mut self, path: PathBuf) -> bool {
        self.hovering_file = false;
        if is_rom_path(&path) {
            self.notice = None;
            self.pending.push(CouchCommand::RomDropped(path));
        } else if self.view == View::Home {
            self.notice = None;
            self.pending.push(CouchCommand::PathDropped(path));
        } else {
            self.notice = Some(
                if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("7z"))
                {
                    "Extract the .7z first, then open the ROM or a single-game ZIP."
                } else {
                    "Open a .z64, .n64, .v64, or single-game ZIP file."
                }
                .to_owned(),
            );
            return false;
        }
        true
    }

    /// Gamepad navigation. Returns whether the event was consumed.
    pub fn handle_gamepad_nav(&mut self, event: GamepadNavEvent) -> bool {
        if let Some(profile) = &mut self.profile {
            return profile.handle_gamepad_nav(event);
        }
        self.handle_nav_internal(event, true)
    }

    fn cycle_quick_subview(&mut self, forward: bool) {
        let cur = QUICK_SUBVIEWS
            .iter()
            .position(|&view| view == self.drawer.quick_subview)
            .unwrap_or(0);
        let step = if forward { 1 } else { QUICK_SUBVIEWS.len() - 1 };
        let next = QUICK_SUBVIEWS[(cur + step) % QUICK_SUBVIEWS.len()];
        self.release_focus();
        self.drawer.quick_subview = next;
        self.drawer.focus_resume_next_frame = next == QuickSubview::Root;
        let sub_idx = quick_subview_index(next);
        if next == QuickSubview::Root {
            self.focus
                .replace_top_scope(FocusViewScope::QuickDrawerRoot);
        } else {
            self.focus
                .replace_top_scope(FocusViewScope::QuickDrawerSubview(sub_idx));
        }
    }

    fn restore_pointer_anchor_for_directional(&mut self, hovered_before: Option<(FocusZoneId, egui::Id)>) -> bool {
        // 1. If the pointer hovered a concrete enabled control, land directly
        //    on that hovered item so mouse -> gamepad/keyboard handoff feels seamless.
        if let Some((hz, hc)) = hovered_before {
            if self.focus.set_active(hz, hc) {
                self.saved_focus_anchor = Some(hc);
                self.focus.sync_egui_focus(self.context());
                self.focus_nav_sync_pending = true;
                return true;
            }
        }
        // 2. Otherwise restore the remembered focus anchor into egui memory so
        //    the directional step continues right from where the user left off
        //    instead of jumping back to the top bar.
        let anchor = self
            .saved_focus_anchor
            .or_else(|| self.focus.active_control());
        if let Some(id) = anchor {
            let valid_in_graph = self.focus.zones().is_empty()
                || self
                    .focus
                    .zones()
                    .iter()
                    .any(|z| z.enabled_controls().any(|c| c.id == id));
            if valid_in_graph {
                self.context().memory_mut(|m| m.request_focus(id));
            }
        }
        false
    }

    fn handle_nav_internal(&mut self, event: GamepadNavEvent, from_gamepad: bool) -> bool {
        if self.view == View::Game && !self.drawer_open && !self.quick_drawer_open {
            return false;
        }
        let was_pointer = self.focus.input_mode() == FocusInputMode::Pointer;
        let hovered_before = self.focus.hovered_target();
        self.focus.on_directional_input();
        if from_gamepad {
            if let Some(pad_set) = self.last_gamepad_glyph_set {
                self.active_glyph_set = pad_set;
            }
        } else {
            self.active_glyph_set = InputGlyphSet::KeyboardMouse;
        }

        let is_directional = matches!(
            event,
            GamepadNavEvent::Up
                | GamepadNavEvent::Down
                | GamepadNavEvent::Left
                | GamepadNavEvent::Right
        );

        // Smooth pointer -> directional handoff: land on hovered control, or
        // restore the remembered anchor so stepping never jumps back to top.
        if was_pointer
            && is_directional
            && self.restore_pointer_anchor_for_directional(hovered_before)
        {
            return true;
        }

        let focused_volume_slider = (self.quick_drawer_open
            && self
                .drawer
                .volume_slider
                .is_some_and(|id| self.context().memory(|m| m.has_focus(id))))
            || (self.view == View::Home
                && self.home.tab == HomeTab::Settings
                && self
                    .home
                    .volume_slider
                    .is_some_and(|id| self.context().memory(|m| m.has_focus(id))));
        if focused_volume_slider
            && matches!(event, GamepadNavEvent::Left | GamepadNavEvent::Right)
        {
            let key = if event == GamepadNavEvent::Right {
                egui::Key::ArrowRight
            } else {
                egui::Key::ArrowLeft
            };
            self.push_key(key, egui::Modifiers::NONE);
            return true;
        }

        // Mirror directional step into the live FocusGraph when zones are populated.
        if !self.focus.zones().is_empty() {
            match event {
                GamepadNavEvent::Up => {
                    let _ = self.focus.navigate(FocusDirection::Up);
                }
                GamepadNavEvent::Down => {
                    let _ = self.focus.navigate(FocusDirection::Down);
                }
                GamepadNavEvent::Left => {
                    let _ = self.focus.navigate(FocusDirection::Left);
                }
                GamepadNavEvent::Right => {
                    let _ = self.focus.navigate(FocusDirection::Right);
                }
                GamepadNavEvent::Activate => {
                    let _ = self.focus.activate();
                }
                GamepadNavEvent::Back => {
                    if matches!(
                        self.focus.back(),
                        super::focus::FocusBackOutcome::BlurredTextEdit(_)
                    ) {
                        self.release_focus();
                        return true;
                    }
                }
                GamepadNavEvent::PrevTab
                | GamepadNavEvent::NextTab
                | GamepadNavEvent::ToggleOverlay
                | GamepadNavEvent::Options => {}
            }
        }

        // 1. Floating F1 Quick Drawer takes navigation priority while open in-game:
        //    D-pad/arrows walk controls strictly inside the Quick Drawer, A/Enter
        //    activates, LB/RB cycle sub-views in place on the modal stack, and
        //    B/Esc unwinds TextEdit -> sub-view -> Quick Drawer close.
        if self.view == View::Game && self.quick_drawer_open {
            match event {
                GamepadNavEvent::Up | GamepadNavEvent::Left => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                }
                GamepadNavEvent::Down | GamepadNavEvent::Right => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                }
                GamepadNavEvent::Activate => {
                    if !self.wants_keyboard_input() {
                        self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                    }
                }
                GamepadNavEvent::Back => {
                    if self.wants_keyboard_input() {
                        self.release_focus();
                    } else if self.drawer.quick_subview != QuickSubview::Root {
                        self.release_focus();
                        self.drawer.return_to_quick_root();
                        self.focus
                            .replace_top_scope(FocusViewScope::QuickDrawerRoot);
                    } else {
                        self.set_quick_drawer_open(false);
                    }
                }
                GamepadNavEvent::ToggleOverlay => {
                    self.set_quick_drawer_open(false);
                }
                GamepadNavEvent::PrevTab => self.cycle_quick_subview(false),
                GamepadNavEvent::NextTab => self.cycle_quick_subview(true),
                GamepadNavEvent::Options => return false,
            }
            return true;
        }

        let focused = self.context().memory(|memory| memory.focused()).is_some();

        // 2a. Free Open-Source Games modal (traps focus cleanly above Home/FTUE).
        if self.view == View::Home && self.free_games_modal_open {
            match event {
                GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                GamepadNavEvent::Options => return false,
                GamepadNavEvent::Up | GamepadNavEvent::Left => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                }
                GamepadNavEvent::Down | GamepadNavEvent::Right => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                }
                GamepadNavEvent::Activate => {
                    if !self.wants_keyboard_input() {
                        self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                    }
                }
                GamepadNavEvent::Back | GamepadNavEvent::ToggleOverlay => {
                    self.release_focus();
                    self.pending.push(CouchCommand::CloseFreeGames);
                }
            }
            return true;
        }

        // 2. Frictionless Join Room modal (highest priority overlay on Home;
        //    Home/FTUE underneath is disabled so focus cannot escape).
        if self.view == View::Home && self.join_modal_open {
            match event {
                GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                GamepadNavEvent::Options => return false,
                GamepadNavEvent::Up | GamepadNavEvent::Left => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                }
                GamepadNavEvent::Down | GamepadNavEvent::Right => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                }
                GamepadNavEvent::Activate => {
                    if !self.wants_keyboard_input() {
                        self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                    }
                }
                GamepadNavEvent::Back | GamepadNavEvent::ToggleOverlay => {
                    if self.wants_keyboard_input() {
                        self.release_focus();
                    } else {
                        self.release_focus();
                        self.pending.push(CouchCommand::CloseJoinModal);
                    }
                }
            }
            return true;
        }

        // 3. Waiting launch card on Home takes priority over FTUE onboarding
        //    so dropping a ROM on first run keeps Cancel / Try Again / fallback actionable.
        if self.view == View::Home && self.launching {
            match event {
                GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                GamepadNavEvent::Activate if !focused => return true,
                GamepadNavEvent::Activate => {
                    if !self.wants_keyboard_input() {
                        self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                    }
                    return true;
                }
                GamepadNavEvent::Left | GamepadNavEvent::Up => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                    return true;
                }
                GamepadNavEvent::Right | GamepadNavEvent::Down => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                    return true;
                }
                GamepadNavEvent::Back => {
                    self.pending.push(CouchCommand::CancelLaunch);
                    return true;
                }
                _ => {}
            }
        }

        // 4. FTUE onboarding screen (never leaks to Home tabs behind it).
        if self.view == View::Home && self.ftue_active {
            match event {
                GamepadNavEvent::Options => return false,
                GamepadNavEvent::Up | GamepadNavEvent::Left | GamepadNavEvent::PrevTab => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                }
                GamepadNavEvent::Down | GamepadNavEvent::Right | GamepadNavEvent::NextTab => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                }
                GamepadNavEvent::Activate => {
                    if !self.wants_keyboard_input() {
                        self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                    }
                }
                GamepadNavEvent::Back | GamepadNavEvent::ToggleOverlay => {
                    if self.wants_keyboard_input() {
                        self.release_focus();
                    } else {
                        self.release_focus();
                        self.pending.push(CouchCommand::SkipFtue);
                    }
                }
            }
            return true;
        }

        // 5. Pre-launch mod profile preview modal on Home: drive focus strictly
        //    through FocusZoneId::MOD_PREVIEW so focus never escapes into Home's
        //    top-bar tabs or bottom couch bar.
        if self.view == View::Home && self.mod_preview_open {
            match event {
                GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                GamepadNavEvent::Left
                | GamepadNavEvent::Up
                | GamepadNavEvent::Right
                | GamepadNavEvent::Down => {
                    let _ = self.focus.ensure_valid_focus();
                    self.focus.sync_egui_focus(self.context());
                    self.saved_focus_anchor = self.focus.active_control();
                    self.focus_nav_sync_pending = true;
                }
                GamepadNavEvent::Activate => {
                    if self.context().memory(|m| m.focused()).is_none() {
                        let _ = self.focus.ensure_valid_focus();
                        self.focus.sync_egui_focus(self.context());
                    }
                    self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                }
                GamepadNavEvent::Back => {
                    self.release_focus();
                    self.pending.push(CouchCommand::DismissModProfilePreview);
                }
                GamepadNavEvent::ToggleOverlay | GamepadNavEvent::Options => return false,
            }
            return true;
        }

        // 5b. Native Build Queue panel/drawer on Home: keep D-pad/keyboard focus
        //     strictly inside FocusZoneId::HOME_BUILD_QUEUE and unwind cleanly on Back.
        if self.view == View::Home
            && self.home.build_queue_open
            && !self.launching
            && !self.ftue_active
            && !self.game_settings_open
        {
            match event {
                GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                GamepadNavEvent::Up | GamepadNavEvent::Left => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                }
                GamepadNavEvent::Down | GamepadNavEvent::Right => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                }
                GamepadNavEvent::Activate => {
                    let focused_in_queue = self.context().memory(|m| m.focused()).is_some_and(|fid| {
                        self.focus.zones().iter().any(|z| {
                            z.id() == FocusZoneId::HOME_BUILD_QUEUE
                                && z.enabled_controls().any(|c| c.id == fid)
                        })
                    });
                    if !focused_in_queue {
                        // Establish visible focus inside Build Queue first; never
                        // fire a command on an unfocused control.
                        if self
                            .focus
                            .zones()
                            .iter()
                            .any(|z| z.id() == FocusZoneId::HOME_BUILD_QUEUE)
                        {
                            let _ = self.focus.ensure_valid_focus();
                            self.focus.sync_egui_focus(self.context());
                            self.saved_focus_anchor = self.focus.active_control();
                        }
                        self.focus_nav_sync_pending = true;
                        return true;
                    }
                    if !self.wants_keyboard_input() {
                        self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                    }
                }
                GamepadNavEvent::Back => {
                    self.home.build_queue_open = false;
                    self.release_focus();
                    self.sync_home_scope();
                }
                GamepadNavEvent::ToggleOverlay | GamepadNavEvent::Options => return false,
            }
            return true;
        }

        // 5c. Full-screen One Pad Controls screen on Home: intercept EVERY
        //     gamepad nav event strictly inside `FocusZoneId::CONTROLLERS` so
        //     LB/RB + A can never switch Home tabs or launch a game behind
        //     Controls.
        if self.view == View::Home
            && self.home.controls_open
            && !self.launching
            && !self.ftue_active
            && !self.game_settings_open
        {
            if self.home.controls_capture.is_some()
                || self.home.controls_state.awaiting_physical_button()
            {
                if event == GamepadNavEvent::Back {
                    if self.home.controls_capture.take().is_some() {
                        self.pending.push(CouchCommand::CancelButtonRemap);
                    } else {
                        self.home.controls_state.screen = crate::controls::OnePadScreen::Main;
                    }
                    self.release_focus();
                    return true;
                }
                // Consume all other nav events while awaiting raw input so
                // pressing A/B/D-pad/LB/RB never drives menus underneath.
                return true;
            }

            match event {
                GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => {
                    // Never leak LB/RB to Home tabs behind Controls.
                    return true;
                }
                GamepadNavEvent::Up => {
                    if !self
                        .home
                        .controls_state
                        .step_target_grid_focus(self.context(), 0, -1)
                    {
                        self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                    }
                }
                GamepadNavEvent::Down => {
                    if !self
                        .home
                        .controls_state
                        .step_target_grid_focus(self.context(), 0, 1)
                    {
                        self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                    }
                }
                GamepadNavEvent::Left => {
                    if self.home.controls_state.screen == crate::controls::OnePadScreen::StickAndPak
                    {
                        self.push_key(egui::Key::ArrowLeft, egui::Modifiers::NONE);
                    } else if !self
                        .home
                        .controls_state
                        .step_target_grid_focus(self.context(), -1, 0)
                    {
                        self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                    }
                }
                GamepadNavEvent::Right => {
                    if self.home.controls_state.screen == crate::controls::OnePadScreen::StickAndPak
                    {
                        self.push_key(egui::Key::ArrowRight, egui::Modifiers::NONE);
                    } else if !self
                        .home
                        .controls_state
                        .step_target_grid_focus(self.context(), 1, 0)
                    {
                        self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                    }
                }
                GamepadNavEvent::Activate => {
                    let focused_in_controls = self.context().memory(|m| m.focused()).is_some_and(|fid| {
                        self.focus.zones().iter().any(|z| {
                            z.id() == FocusZoneId::CONTROLLERS
                                && z.enabled_controls().any(|c| c.id == fid)
                        })
                    });
                    if !focused_in_controls {
                        if self
                            .focus
                            .zones()
                            .iter()
                            .any(|z| z.id() == FocusZoneId::CONTROLLERS)
                        {
                            let _ = self.focus.ensure_valid_focus();
                            self.focus.sync_egui_focus(self.context());
                            self.saved_focus_anchor = self.focus.active_control();
                        }
                        self.focus_nav_sync_pending = true;
                        return true;
                    }
                    if !self.wants_keyboard_input() {
                        self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                    }
                }
                GamepadNavEvent::Back => {
                    use crate::controls::OnePadScreen;
                    if self.home.controls_state.profile_picker_open {
                        self.home.controls_state.profile_picker_open = false;
                    } else {
                        match self.home.controls_state.screen {
                            OnePadScreen::ChangeButton => {
                                if self.home.controls_state.selected_physical.is_some() {
                                    self.home.controls_state.selected_physical = None;
                                    self.home.controls_state.preview_target = None;
                                } else {
                                    self.home.controls_state.screen = OnePadScreen::Main;
                                }
                            }
                            OnePadScreen::KeepLayout => {
                                if self.home.controls_state.keep_custom_naming {
                                    self.home.controls_state.keep_custom_naming = false;
                                } else {
                                    self.home.controls_state.screen = OnePadScreen::Main;
                                }
                            }
                            OnePadScreen::StickAndPak => {
                                self.home.controls_state.screen = OnePadScreen::Main;
                            }
                            OnePadScreen::Main => {
                                self.home.controls_open = false;
                                self.home.controls_capture = None;
                                self.home.controls_state.reset_subscreen();
                                self.release_focus();
                                self.sync_home_scope();
                            }
                        }
                    }
                }
                GamepadNavEvent::ToggleOverlay | GamepadNavEvent::Options => return true,
            }
            return true;
        }

        // 6. Standard Home tabs (Library / Online & Room Lobby / Settings / Add ROM)
        //    and Tab Docked Drawer.
        match event {
            GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => {
                let in_staging = self.view == View::Home
                    && self.home.tab == HomeTab::Multiplayer
                    && self.in_room_lobby;
                if in_staging {
                    let staging_quick_chat_ok = from_gamepad
                        && !self.wants_keyboard_input()
                        && self.profile.is_none()
                        && !self.ftue_active
                        && !self.join_modal_open
                        && !self.free_games_modal_open
                        && !self.launching
                        && !self.mod_preview_open
                        && !self.game_settings_open;
                    if staging_quick_chat_ok {
                        if event == GamepadNavEvent::NextTab {
                            self.home.pending_send_quick_chat = true;
                        } else {
                            self.home.pending_cycle_quick_chat = true;
                        }
                        return true;
                    }
                    // Ignore keyboard PageUp/PageDown (and gamepad LB/RB while typing
                    // or in a modal) so they never send chat or switch tabs away.
                    return false;
                }
                self.release_focus();
                match self.view {
                    View::Home if self.home.tab == HomeTab::Library => {
                        self.home.cycle_filter(event == GamepadNavEvent::NextTab);
                    }
                    View::Home => {
                        const TABS: [HomeTab; 4] = [
                            HomeTab::Library,
                            HomeTab::Multiplayer,
                            HomeTab::Settings,
                            HomeTab::AddRom,
                        ];
                        let step = if event == GamepadNavEvent::NextTab {
                            1
                        } else {
                            TABS.len() - 1
                        };
                        let at = TABS.iter().position(|&t| t == self.home.tab).unwrap_or(0);
                        self.home.tab = TABS[(at + step) % TABS.len()];
                        self.sync_home_scope();
                    }
                    View::Game => {
                        const TABS: [DrawerTab; 4] = [
                            DrawerTab::Couch,
                            DrawerTab::Saves,
                            DrawerTab::VisualsAndMods,
                            DrawerTab::Export,
                        ];
                        let step = if event == GamepadNavEvent::NextTab {
                            1
                        } else {
                            TABS.len() - 1
                        };
                        let at = TABS.iter().position(|&t| t == self.drawer.tab).unwrap_or(0);
                        self.drawer.tab = TABS[(at + step) % TABS.len()];
                    }
                }
            }
            GamepadNavEvent::Up | GamepadNavEvent::Down => {
                let down = event == GamepadNavEvent::Down;
                let count = self.visible_games.len();
                let cols = self.home.grid_columns();
                let on_multi_row_grid = self.view == View::Home
                    && self.home.tab == HomeTab::Library
                    && !self.home.options_open
                    && !focused
                    && !self.wants_keyboard_input()
                    && count > cols;
                if on_multi_row_grid {
                    let target = if down {
                        let next = self.home.selected + cols;
                        if next < count {
                            Some(next)
                        } else if self.home.selected / cols < (count - 1) / cols {
                            Some(count - 1)
                        } else {
                            None
                        }
                    } else {
                        self.home.selected.checked_sub(cols)
                    };
                    if let Some(next_idx) = target {
                        self.home.selected = next_idx;
                        let id = self.visible_games[next_idx].0.clone();
                        self.home.preferred_id = Some(id.clone());
                        self.home.active_id = Some(id);
                        self.home.reveal_selected = true;
                    } else if down {
                        self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                    } else {
                        self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                    }
                } else if down {
                    self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                } else {
                    self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                }
            }
            GamepadNavEvent::Left | GamepadNavEvent::Right => {
                let right = event == GamepadNavEvent::Right;
                let count = self.visible_games.len();
                if self.view == View::Home
                    && self.home.tab == HomeTab::Library
                    && !self.home.options_open
                    && count > 0
                    && !self.wants_keyboard_input()
                {
                    self.release_focus();
                    let step = if right { 1 } else { count - 1 };
                    self.home.selected = (self.home.selected + step) % count;
                    let id = self.visible_games[self.home.selected].0.clone();
                    self.home.preferred_id = Some(id.clone());
                    self.home.active_id = Some(id);
                    self.home.reveal_selected = true;
                } else {
                    let key = if right {
                        egui::Key::ArrowRight
                    } else {
                        egui::Key::ArrowLeft
                    };
                    self.push_key(key, egui::Modifiers::NONE);
                }
            }
            GamepadNavEvent::Activate => {
                let on_shelf = self.view == View::Home
                    && self.home.tab == HomeTab::Library
                    && !self.home.options_open
                    && !focused;
                if on_shelf {
                    if let Some((id, available)) = self.visible_games.get(self.home.selected) {
                        if *available {
                            self.pending.push(CouchCommand::Play { id: id.clone() });
                        }
                    }
                } else if !self.wants_keyboard_input() {
                    self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                }
            }
            GamepadNavEvent::Back => {
                if self.wants_keyboard_input() {
                    self.release_focus();
                } else if self.view == View::Home && self.home.controls_capture.is_some() {
                    self.home.controls_capture = None;
                    self.pending.push(CouchCommand::CancelButtonRemap);
                } else if self.view == View::Home && self.home.controls_open {
                    self.home.controls_open = false;
                    self.release_focus();
                } else if self.view == View::Home && self.home.options_open {
                    self.home.options_open = false;
                    self.release_focus();
                } else if focused {
                    self.release_focus();
                } else if self.view == View::Game && self.quick_drawer_open {
                    self.set_quick_drawer_open(false);
                } else if self.view == View::Game {
                    self.set_drawer_open(false);
                } else if self.view == View::Home && self.game_settings_open {
                    self.pending.push(CouchCommand::CloseGameSettings);
                } else if self.home.tab != HomeTab::Library {
                    self.home.tab = HomeTab::Library;
                    self.sync_home_scope();
                } else if self.home.has_active_filter() {
                    self.home.clear_filter();
                } else {
                    return false;
                }
            }
            GamepadNavEvent::Options => {
                if self.view == View::Home
                    && self.home.tab == HomeTab::Multiplayer
                    && self.in_room_lobby
                    && !self.wants_keyboard_input()
                {
                    self.home.pending_toggle_peer_options = true;
                    return true;
                }
                let can_toggle = self.view == View::Home
                    && self.home.tab == HomeTab::Library
                    && !self.launching
                    && !self.game_settings_open
                    && !self.wants_keyboard_input()
                    && !self.visible_games.is_empty();
                if can_toggle {
                    self.home.options_open = !self.home.options_open;
                    if !self.home.options_open {
                        self.release_focus();
                    }
                    return true;
                }
                return false;
            }
            GamepadNavEvent::ToggleOverlay => return false,
        }
        true
    }

    /// Route one winit event. Returns `true` when the game must not see it.
    ///
    /// In game, `Tab` toggles the docked drawer while `F1` (handled by the
    /// shell) toggles the floating Quick Drawer; arrows / Enter / Space / Esc
    /// traverse the Quick Drawer and unwind sub-views cleanly without leaking
    /// keys to the game. Key releases are never consumed, so a key held when
    /// chat gains focus cannot stick down in the game.
    #[cfg(feature = "winit")]
    pub fn on_window_event(
        &mut self,
        event: &winit::event::WindowEvent,
        scale_factor: f32,
    ) -> bool {
        use winit::event::{ElementState, WindowEvent};
        use winit::keyboard::{Key, NamedKey};

        let effective_scale = self.effective_scale(scale_factor);

        match event {
            WindowEvent::HoveredFile(_) => self.file_hovered(),
            WindowEvent::HoveredFileCancelled => self.file_hover_cancelled(),
            WindowEvent::DroppedFile(path) => {
                self.file_dropped(path.clone());
            }
            WindowEvent::Focused(false) => {
                if let Some(pos) = self.cursor {
                    self.events.push(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                self.release_push_to_talk();
            }
            WindowEvent::KeyboardInput { event: key, .. } => {
                let pressed = key.state == ElementState::Pressed;
                let typing = self.wants_keyboard_input();
                if pressed {
                    self.active_glyph_set = InputGlyphSet::KeyboardMouse;
                }
                if self.profile.is_some() {
                    self.winit_input
                        .translate(event, effective_scale, true, &mut self.events);
                    return true;
                }
                if self.view == View::Game && key.logical_key == Key::Named(NamedKey::Tab) {
                    if pressed && !key.repeat {
                        self.toggle_drawer();
                    }
                    return pressed;
                }
                if self.view == View::Game && self.quick_drawer_open {
                    // Preserve shell function keys (F1 Quick Drawer toggle, F2/F12
                    // screenshots, F3 HUD, F11 fullscreen) for WindowApp::handle_key.
                    if is_shell_function_key(&key.logical_key) {
                        return false;
                    }
                    if typing {
                        if pressed && key.logical_key == Key::Named(NamedKey::Escape) {
                            self.release_focus();
                            return true;
                        }
                        self.winit_input
                            .translate(event, effective_scale, true, &mut self.events);
                        return pressed;
                    }
                    if pressed {
                        let nav = match key.logical_key {
                            Key::Named(NamedKey::ArrowUp) => Some(GamepadNavEvent::Up),
                            Key::Named(NamedKey::ArrowDown) => Some(GamepadNavEvent::Down),
                            Key::Named(NamedKey::ArrowLeft) => Some(GamepadNavEvent::Left),
                            Key::Named(NamedKey::ArrowRight) => Some(GamepadNavEvent::Right),
                            Key::Named(NamedKey::Enter | NamedKey::Space) => {
                                Some(GamepadNavEvent::Activate)
                            }
                            Key::Named(NamedKey::Escape) if !key.repeat => {
                                Some(GamepadNavEvent::Back)
                            }
                            Key::Named(NamedKey::PageUp) => Some(GamepadNavEvent::PrevTab),
                            Key::Named(NamedKey::PageDown) => Some(GamepadNavEvent::NextTab),
                            _ => None,
                        };
                        if let Some(nav) = nav {
                            self.handle_nav_internal(nav, false);
                        }
                        // Consume every non-function key press while Quick Drawer is open.
                        return true;
                    }
                    return false;
                }
                if self.view == View::Game && self.quick_chat_open {
                    if pressed && key.logical_key == Key::Named(NamedKey::Escape) {
                        self.quick_chat_open = false;
                        self.quick_chat_input.clear();
                        self.last_quick_chat_rect = None;
                        self.release_focus();
                        return true;
                    }
                    self.winit_input
                        .translate(event, effective_scale, true, &mut self.events);
                    return pressed;
                }
                if self.view == View::Game && !typing {
                    if let winit::keyboard::PhysicalKey::Code(code) = key.physical_key {
                        let mods = self.winit_input.modifiers();
                        if self.try_open_quick_chat_key(code, pressed, key.repeat, mods) {
                            return true;
                        }
                    }
                    return false;
                }
                if pressed && key.logical_key == Key::Named(NamedKey::Escape) && typing {
                    self.release_focus();
                    return true;
                }
                if self.view == View::Home && !typing && pressed {
                    let mods = self.winit_input.modifiers();
                    let no_shortcut_mods = !mods.command && !mods.ctrl && !mods.alt;
                    let online_shortcuts_ok = self.home.tab == HomeTab::Multiplayer
                        && !self.ftue_active
                        && !self.join_modal_open
                        && !self.free_games_modal_open
                        && !self.launching
                        && !self.mod_preview_open
                        && !self.game_settings_open
                        && !self.home.build_queue_open;
                    if online_shortcuts_ok && !key.repeat && no_shortcut_mods {
                        if let Key::Character(ch) = &key.logical_key {
                            if !self.in_room_lobby {
                                if ch.eq_ignore_ascii_case("c") {
                                    self.home.create_room_open = !self.home.create_room_open;
                                    return true;
                                } else if ch.eq_ignore_ascii_case("r") {
                                    self.pending.push(CouchCommand::RefreshOpenRooms);
                                    return true;
                                }
                            } else if ch.eq_ignore_ascii_case("y") {
                                self.pending.push(CouchCommand::CopyRoomLink);
                                return true;
                            } else if ch.eq_ignore_ascii_case("x") {
                                self.home.pending_toggle_peer_options = true;
                                return true;
                            } else if ch.eq_ignore_ascii_case("q") {
                                self.home.pending_send_quick_chat = true;
                                return true;
                            }
                        }
                    }
                    let library_shortcuts_ok = self.home.tab == HomeTab::Library
                        && !self.ftue_active
                        && !self.join_modal_open
                        && !self.free_games_modal_open
                        && !self.launching
                        && !self.mod_preview_open
                        && !self.game_settings_open
                        && !self.home.build_queue_open;
                    if library_shortcuts_ok && !key.repeat && no_shortcut_mods {
                        if let Key::Character(ch) = &key.logical_key {
                            if ch.eq_ignore_ascii_case("s") {
                                if let Some((id, _)) = self.visible_games.get(self.home.selected) {
                                    self.home.options_open = false;
                                    self.pending.push(CouchCommand::ManageSaves { id: id.clone() });
                                    return true;
                                }
                            } else if ch.eq_ignore_ascii_case("o") {
                                if !self.visible_games.is_empty() {
                                    self.home.options_open = !self.home.options_open;
                                    return true;
                                }
                            } else if ch == "/" {
                                self.home.search_open = true;
                                self.home.focus_search_next_frame = true;
                                return true;
                            }
                        }
                    }
                    let focused = self.context().memory(|memory| memory.focused()).is_some();
                    let nav = match key.logical_key {
                        Key::Named(NamedKey::ArrowUp) => Some(GamepadNavEvent::Up),
                        Key::Named(NamedKey::ArrowDown) => Some(GamepadNavEvent::Down),
                        Key::Named(NamedKey::ArrowLeft) => Some(GamepadNavEvent::Left),
                        Key::Named(NamedKey::ArrowRight) => Some(GamepadNavEvent::Right),
                        Key::Named(NamedKey::Enter) => Some(GamepadNavEvent::Activate),
                        Key::Named(NamedKey::PageUp) => Some(GamepadNavEvent::PrevTab),
                        Key::Named(NamedKey::PageDown) => Some(GamepadNavEvent::NextTab),
                        Key::Named(NamedKey::Escape)
                            if self.home.options_open
                                || self.free_games_modal_open
                                || self.join_modal_open
                                || self.ftue_active
                                || self.launching
                                || self.mod_preview_open
                                || self.game_settings_open
                                || self.home.build_queue_open
                                || focused
                                || self.home.tab != HomeTab::Library
                                || (self.home.tab == HomeTab::Library
                                    && self.home.has_active_filter()) =>
                        {
                            Some(GamepadNavEvent::Back)
                        }
                        _ => None,
                    };
                    if let Some(nav) = nav {
                        return self.handle_nav_internal(nav, false);
                    }
                    if matches!(key.logical_key, Key::Named(NamedKey::Tab)) {
                        self.focus.on_directional_input();
                    }
                }
                self.winit_input
                    .translate(event, effective_scale, true, &mut self.events);
                return pressed;
            }
            _ => {
                self.winit_input
                    .translate(event, effective_scale, false, &mut self.events);
                if let Some(&egui::Event::PointerMoved(pos)) = self.events.last() {
                    self.cursor = Some(pos);
                    self.note_pointer_handoff(pos);
                } else if matches!(
                    event,
                    WindowEvent::MouseInput {
                        state: ElementState::Pressed,
                        ..
                    }
                ) {
                    self.active_glyph_set = InputGlyphSet::KeyboardMouse;
                }
                return self.pointer_press_consumed_by_overlay(self.cursor)
                    && matches!(
                        event,
                        WindowEvent::MouseInput {
                            state: ElementState::Pressed,
                            ..
                        } | WindowEvent::MouseWheel { .. }
                    );
            }
        }
        false
    }

    /// Harvest enabled focusable widgets from the just-painted `egui` pass into
    /// [`FocusGraph`], track pointer hover anchors, and enforce strict modal
    /// focus trapping so focus can never escape an active modal or Quick Drawer.
    fn sync_live_focus_graph(
        &mut self,
        zone_id: FocusZoneId,
        layout: ZoneLayout,
        bounds: HarvestBounds,
        layer_filter: Option<egui::LayerId>,
        strict_modal: bool,
    ) {
        let ctx = self.context().clone();
        self.focus.begin_frame();
        let (zone, hovered_id) =
            harvest_focus_zone_from_pass(&ctx, zone_id, layout, bounds, layer_filter);
        let zone_has_controls = zone.has_enabled_controls();
        self.focus.register_zone(zone);

        if self.focus.input_mode() == FocusInputMode::Pointer {
            if let Some(hid) = hovered_id {
                self.focus.on_pointer_hover(zone_id, hid);
                self.saved_focus_anchor = Some(hid);
            }
            if !self.wants_keyboard_input() {
                self.focus.sync_egui_focus(&ctx);
            }
            self.focus_nav_sync_pending = false;
            return;
        }

        let focused = ctx.memory(|m| m.focused());
        let focused_in_zone = focused.is_some_and(|fid| {
            self.focus
                .zones()
                .iter()
                .any(|z| z.enabled_controls().any(|c| c.id == fid))
        });

        if strict_modal {
            if focused_in_zone {
                if let Some(fid) = focused {
                    let _ = self.focus.set_active(zone_id, fid);
                    self.saved_focus_anchor = Some(fid);
                }
            } else if zone_has_controls
                && (focused.is_some()
                    || self.focus_nav_sync_pending
                    || zone_id == FocusZoneId::HOME_BUILD_QUEUE)
            {
                // Clamp escaped focus or initialize missing modal focus
                // deterministically inside the active modal zone.
                let _ = self.focus.ensure_valid_focus();
                self.focus.sync_egui_focus(&ctx);
                self.saved_focus_anchor = self.focus.active_control();
                ctx.request_repaint();
            } else if !zone_has_controls && focused.is_some() {
                // Empty/stubbed modal still traps focus: never let underlying
                // Home controls keep focus behind it.
                ctx.memory_mut(|m| {
                    if let Some(fid) = m.focused() {
                        m.surrender_focus(fid);
                    }
                });
            }
        } else if focused_in_zone {
            if let Some(fid) = focused {
                let _ = self.focus.set_active(zone_id, fid);
                self.saved_focus_anchor = Some(fid);
            }
        } else if self.focus_nav_sync_pending && zone_has_controls {
            let _ = self.focus.ensure_valid_focus();
            self.focus.sync_egui_focus(&ctx);
            self.saved_focus_anchor = self.focus.active_control();
        }
        self.focus_nav_sync_pending = false;
    }

    /// Run one home-view frame.
    pub fn run_home(
        &mut self,
        viewport_px: (u32, u32),
        scale_factor: f32,
        snapshot: &CouchHomeSnapshot<'_>,
    ) -> CouchFrame {
        if self.view == View::Game {
            self.release_push_to_talk();
            self.release_focus();
            self.view = View::Home;
        }
        self.sync_host_glyph_set(snapshot.glyph_set);
        self.launching = snapshot.launch.is_some();
        self.ftue_active = !self.launching
            && snapshot.ftue.as_ref().is_some_and(|ftue| ftue.visible);
        if self.join_modal_open && !snapshot.join_modal_open {
            self.home.join_modal.last_preflight_input.clear();
        }
        self.join_modal_open = snapshot.join_modal_open;
        self.free_games_modal_open = snapshot.homebrew.is_some_and(|hb| hb.open);
        self.mod_preview_open = snapshot.mod_profile_preview.is_some();
        self.game_settings_open = snapshot.game_settings.is_some();
        self.in_room_lobby = snapshot.room.is_some();
        self.sync_home_scope();

        let visible = filtered_indices(
            snapshot.games,
            &self.home.search_query,
            self.home.recent_only,
            &self.home.filter,
            self.home.sort,
        );
        resolve_selection(snapshot.games, &visible, &mut self.home);

        let (raw, _) = self.raw_input(viewport_px, scale_factor);
        let screen_rect = raw.screen_rect.unwrap_or(Rect::ZERO);
        let mut commands = std::mem::take(&mut self.pending);
        let ctx = self.context().clone();
        let active_glyph_set = self.active_glyph_set;
        let mut effective_snapshot = snapshot.clone();
        effective_snapshot.glyph_set = active_glyph_set;
        if let Some(ftue) = effective_snapshot.ftue.as_mut() {
            ftue.glyph_set = active_glyph_set;
        }
        let snapshot = &effective_snapshot;
        let (home, ftue_view, focus, scale_mode, hovering, notice) = (
            &mut self.home,
            &mut self.ftue_view,
            &mut self.focus,
            &mut self.scale_mode,
            self.hovering_file,
            &self.notice,
        );
        let mut ptt = false;
        let mut join_modal_layer = None;
        let mut free_games_layer = None;
        let player = snapshot
            .profiles
            .iter()
            .find(|p| Some(p.id.as_str()) == snapshot.active_player);
        let photo = |id: &str| {
            snapshot
                .photos
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, t)| *t)
        };
        let mut open_picker = false;
        let mut close_picker = false;
        let build_queue_was_open = home.build_queue_open;
        let build_queue_allowed = snapshot.launch.is_none()
            && !snapshot.ftue.as_ref().is_some_and(|ftue| ftue.visible)
            && !snapshot.join_modal_open
            && !snapshot.homebrew.is_some_and(|hb| hb.open)
            && snapshot.mod_profile_preview.is_none()
            && snapshot.game_settings.is_none()
            && self.profile.is_none();
        let build_queue_drawn = build_queue_was_open && build_queue_allowed;
        let profile = &mut self.profile;
        let full_output = ctx.run_ui(raw, |ui| {
            if snapshot.build_queue.is_some_and(|q| !q.active.is_empty()) {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(250));
            }
            let mut draw_base = |ui: &mut egui::Ui, commands: &mut Vec<CouchCommand>| {
                let drew_ftue = snapshot.launch.is_none()
                    && snapshot
                        .ftue
                        .as_ref()
                        .filter(|ftue| ftue.visible)
                        .is_some_and(|ftue| {
                            super::ftue::draw_with_games(
                                ui,
                                ftue,
                                snapshot.games,
                                hovering,
                                ftue_view,
                                commands,
                            )
                        });
                if drew_ftue {
                    if let Some(error) = snapshot.error.or(notice.as_deref()) {
                        ui.painter().text(
                            screen_rect.center_bottom() - egui::vec2(0., 16.),
                            egui::Align2::CENTER_BOTTOM,
                            error,
                            super::theme::ui_medium(13.),
                            super::theme::ALERT,
                        );
                    }
                }
                if !drew_ftue {
                    let outcome = draw_home(
                        ui,
                        snapshot,
                        home,
                        scale_mode,
                        hovering,
                        notice.as_deref(),
                        player,
                        player.and_then(|p| photo(&p.id)),
                        commands,
                    );
                    ptt = outcome.ptt_held;
                    open_picker |= outcome.open_profile_picker;
                } else if let Some(active) = player.filter(|_| {
                    snapshot.launch.is_none()
                        && snapshot.room.is_none()
                        && snapshot.mod_profile_preview.is_none()
                        && snapshot.game_settings.is_none()
                }) {
                    let width = (screen_rect.width() * 0.35).min(238.);
                    let pad = (screen_rect.width() * 0.045).min(58.);
                    let chip_rect = Rect::from_min_size(
                        egui::pos2(screen_rect.right() - pad - width, screen_rect.top() + 10.),
                        egui::vec2(width, 40.),
                    );
                    let mut chip = super::widgets::child_at(ui, chip_rect);
                    let mut zone = FocusZone::new(FocusZoneId::HOME_TOP_BAR);
                    if super::profile_picker::draw_profile_chip(
                        &mut chip,
                        active,
                        photo(&active.id),
                        &mut zone,
                    )
                    .clicked()
                    {
                        open_picker = true;
                    }
                }
            };
            if let (Some(picker), Some(active)) = (profile.as_mut(), player) {
                ui.add_enabled_ui(false, |ui| draw_base(ui, &mut commands));
                if let Some(action) = super::profile_picker::draw_profile_modal(
                    ui,
                    snapshot.profiles,
                    &active.id,
                    photo,
                    picker,
                ) {
                    use super::profile_picker::ProfilePickerAction::*;
                    close_picker = !matches!(action, PickCustomAvatar | DiscardPhoto);
                    commands.push(CouchCommand::Profile(action));
                }
            } else if let Some(homebrew) = snapshot
                .homebrew
                .as_ref()
                .filter(|hb| hb.open && snapshot.ftue.as_ref().is_some_and(|f| f.visible))
            {
                ui.add_enabled_ui(false, |ui| draw_base(ui, &mut commands));
                let _ = super::free_games_modal::draw(
                    ui,
                    snapshot,
                    homebrew,
                    &mut home.free_games_modal,
                    &mut commands,
                );
                let layer_id = egui::LayerId::new(
                    egui::Order::Foreground,
                    egui::Id::new(super::free_games_modal::LAYER_ID_SALT),
                );
                ui.ctx().memory_mut(|m| m.set_modal_layer(layer_id));
                free_games_layer = Some(layer_id);
            } else if snapshot.join_modal_open {
                // Disable underlying Home/FTUE layer so focus and pointer clicks
                // cannot escape beneath the Join Room modal.
                ui.add_enabled_ui(false, |ui| draw_base(ui, &mut commands));
                let _ = super::join_modal::draw(ui, snapshot, &mut home.join_modal, &mut commands);
                let layer_id = egui::LayerId::new(
                    egui::Order::Foreground,
                    egui::Id::new("fn64-join-modal-layer"),
                );
                ui.ctx().memory_mut(|m| m.set_modal_layer(layer_id));
                join_modal_layer = Some(layer_id);
            } else {
                draw_base(ui, &mut commands);
                if !build_queue_was_open && home.build_queue_open && build_queue_allowed {
                    // Build Queue just opened during this frame's click/activation;
                    // immediately schedule the first Build Queue render pass.
                    ui.ctx().request_repaint();
                }
                let _ = focus.apply_scroll_into_view(ui, SCROLL_INTO_VIEW_MARGIN_PT);
            }
        });
        let build_queue_just_opened =
            !build_queue_was_open && self.home.build_queue_open && build_queue_allowed;
        if build_queue_just_opened {
            self.release_focus();
            self.focus_nav_sync_pending = true;
            self.sync_home_scope();
        }
        if ptt != self.ptt_held {
            self.ptt_held = ptt;
            commands.push(CouchCommand::SetPushToTalk(ptt));
        }
        self.last_join_modal_layer = join_modal_layer;
        self.last_free_games_layer = free_games_layer;
        if open_picker || close_picker || self.profile.is_some() {
            if open_picker || close_picker {
                self.release_focus();
                self.profile = open_picker.then(Default::default);
                ctx.request_repaint();
            }
            return finish(full_output, commands);
        }

        let (zone_id, layout, bounds, layer_filter, strict_modal) =
            if self.free_games_modal_open {
                (
                    FocusZoneId::FREE_GAMES_MODAL,
                    ZoneLayout::VerticalList,
                    HarvestBounds::Any,
                    free_games_layer,
                    free_games_layer.is_some(),
                )
            } else if snapshot.join_modal_open {
            (
                FocusZoneId::JOIN_MODAL,
                ZoneLayout::VerticalList,
                HarvestBounds::Any,
                join_modal_layer,
                true,
            )
        } else if self.mod_preview_open {
            let body_rect = Rect::from_min_max(
                Pos2::new(screen_rect.left(), screen_rect.top() + HOME_TOP_BAR_PT),
                Pos2::new(
                    screen_rect.right(),
                    (screen_rect.bottom() - HOME_COUCH_BAR_PT).max(screen_rect.top() + HOME_TOP_BAR_PT),
                ),
            );
            (
                FocusZoneId::MOD_PREVIEW,
                ZoneLayout::HorizontalRow,
                HarvestBounds::Rect(body_rect),
                None,
                true,
            )
        } else if self.launching {
            (
                FocusZoneId::HOME_LAUNCH,
                ZoneLayout::HorizontalRow,
                HarvestBounds::Any,
                None,
                false,
            )
        } else if self.home.controls_open
            && !self.launching
            && !self.ftue_active
            && !self.game_settings_open
        {
            (
                FocusZoneId::CONTROLLERS,
                ZoneLayout::VerticalList,
                HarvestBounds::Any,
                None,
                true,
            )
        } else if build_queue_drawn {
            let top_h = if screen_rect.width() < 960.0 {
                46.0
            } else {
                HOME_TOP_BAR_PT
            };
            let body_rect = Rect::from_min_max(
                Pos2::new(screen_rect.left(), screen_rect.top() + top_h),
                Pos2::new(screen_rect.right(), f32::INFINITY),
            );
            (
                FocusZoneId::HOME_BUILD_QUEUE,
                ZoneLayout::VerticalList,
                HarvestBounds::Rect(body_rect),
                None,
                true,
            )
        } else if self.ftue_active {
            (
                FocusZoneId::FTUE_STEP_1,
                ZoneLayout::VerticalList,
                HarvestBounds::Any,
                None,
                false,
            )
        } else {
            let zid = match self.home.tab {
                HomeTab::Library => FocusZoneId::HOME_LIBRARY,
                HomeTab::Multiplayer if self.in_room_lobby => FocusZoneId::HOME_ROOM,
                HomeTab::Multiplayer => FocusZoneId::HOME_MULTIPLAYER,
                HomeTab::Settings => FocusZoneId::HOME_SETTINGS,
                HomeTab::AddRom => FocusZoneId::HOME_ADD_ROM,
            };
            (zid, ZoneLayout::VerticalList, HarvestBounds::Any, None, false)
        };
        if !build_queue_just_opened {
            self.sync_live_focus_graph(zone_id, layout, bounds, layer_filter, strict_modal);
        }

        let post_visible = filtered_indices(
            snapshot.games,
            &self.home.search_query,
            self.home.recent_only,
            &self.home.filter,
            self.home.sort,
        );
        resolve_selection(snapshot.games, &post_visible, &mut self.home);
        self.visible_games = post_visible
            .into_iter()
            .map(|idx| {
                let game = &snapshot.games[idx];
                (game.id.to_owned(), game.available)
            })
            .collect();
        finish(full_output, commands)
    }

    /// Run one in-game frame. Paints the `Tab` docked drawer and/or the
    /// Floating `F1` Quick Drawer over the host's game image; when both are
    /// collapsed, paints nothing (except standing warnings / toasts).
    pub fn run_game(
        &mut self,
        viewport_px: (u32, u32),
        scale_factor: f32,
        snapshot: &GameSnapshot<'_>,
    ) -> CouchFrame {
        if self.view == View::Home {
            self.release_focus();
            self.home.options_open = false;
            self.ftue_active = false;
            self.join_modal_open = false;
            self.free_games_modal_open = false;
            self.mod_preview_open = false;
            self.in_room_lobby = false;
            self.view = View::Game;
            self.focus
                .transition_to_scope(FocusViewScope::DockedDrawer);
            if self.quick_drawer_open {
                self.focus.push_modal_scope(FocusViewScope::QuickDrawerRoot);
            }
        }
        self.sync_host_glyph_set(snapshot.glyph_set);

        let (raw, scale) = self.raw_input(viewport_px, scale_factor);
        let rail_rect = points(compute_command_rail_rect(viewport_px, scale), scale);
        let mut commands = std::mem::take(&mut self.pending);
        let ctx = self.context().clone();
        let quick_open = self.quick_drawer_open;
        let active_glyph_set = self.active_glyph_set;
        let mut effective_snapshot = snapshot.clone();
        effective_snapshot.glyph_set = active_glyph_set;
        if let Some(studio) = effective_snapshot.controller_studio.as_mut() {
            studio.glyph_set = active_glyph_set;
        }
        let snapshot = &effective_snapshot;
        let (drawer, focus) = (&mut self.drawer, &mut self.focus);
        let mut ptt = false;
        let mut close_quick = false;
        self.in_game_room = snapshot.room.is_some();
        if quick_open || !self.in_game_room {
            self.quick_chat_open = false;
            self.quick_chat_input.clear();
            self.last_quick_chat_rect = None;
        }
        let quick_chat_open = self.quick_chat_open && !quick_open && self.in_game_room;
        let quick_chat_focus = std::mem::take(&mut self.quick_chat_focus_next);
        let quick_chat_input = &mut self.quick_chat_input;
        let mut close_quick_chat = false;
        let mut quick_chat_rect: Option<Rect> = None;
        let full_output = ctx.run_ui(raw, |ui| {
            let screen = ui.max_rect();
            if let Some(room) = snapshot.room.filter(|room| !room.cheat_labels.is_empty()) {
                let painter = ui.painter();
                let text = format!("Host Cheats Active ({})", room.cheat_labels.len());
                let galley = painter.layout_no_wrap(
                    text,
                    super::theme::ui_semibold(12.0),
                    super::theme::AMBER,
                );
                let rect = egui::Rect::from_min_size(
                    ui.max_rect().left_bottom() + egui::vec2(12.0, -38.0),
                    galley.size() + egui::vec2(20.0, 10.0),
                );
                painter.rect_filled(rect, 12, super::theme::CANVAS);
                painter.galley(
                    rect.min + egui::vec2(10.0, 5.0),
                    galley,
                    super::theme::AMBER,
                );
            }
            if quick_open {
                let outcome = draw_quick_drawer(
                    ui,
                    rail_rect,
                    snapshot,
                    drawer,
                    focus,
                    &mut commands,
                );
                let _ = focus.apply_scroll_into_view(ui, SCROLL_INTO_VIEW_MARGIN_PT);
                close_quick = outcome.close_quick;
                ptt |= outcome.ptt_held;
            } else if snapshot.room.is_some() {
                super::room::draw_playing_hud(ui.ctx(), screen, snapshot, quick_chat_open);
                if quick_chat_open {
                    if let Some(room) = &snapshot.room {
                        let (closed, rect) = super::room::draw_quick_chat_overlay(
                            ui.ctx(),
                            room,
                            quick_chat_input,
                            quick_chat_focus,
                            &mut commands,
                        );
                        close_quick_chat = closed;
                        quick_chat_rect = Some(rect);
                    }
                }
            }
            let right = if quick_open {
                rail_rect.left()
            } else {
                screen.right()
            };
            let mut game = screen.with_max_x(right);
            if let Some(text) = snapshot.warning {
                let warning = draw_toast(ui, game, &Toast { text, failed: true });
                game.min.y = warning.bottom() - 8.0;
            }
            if let Some(toast) = &snapshot.toast {
                draw_toast(ui, game, toast);
            }
        });
        if close_quick_chat {
            self.quick_chat_open = false;
            self.last_quick_chat_rect = None;
            self.release_focus();
        } else {
            self.last_quick_chat_rect = quick_chat_open.then_some(quick_chat_rect).flatten();
        }
        self.last_docked_rect = None;
        self.last_quick_rect = quick_open.then_some(rail_rect);

        if quick_open {
            let zone_id = quick_subview_zone_id(self.drawer.quick_subview);
            // Keep vertically scrolled offscreen controls inside the Quick
            // Drawer's horizontal column registered in the focus zone so D-pad
            // Down can traverse into expanded disclosures and scroll them into
            // view instead of clamping back to the header.
            self.sync_live_focus_graph(
                zone_id,
                ZoneLayout::VerticalList,
                HarvestBounds::HorizontalSpan {
                    left: rail_rect.left(),
                    right: rail_rect.right(),
                },
                None,
                true,
            );
        } else {
            self.focus.begin_frame();
        }

        if close_quick {
            self.set_quick_drawer_open(false);
        }
        if ptt != self.ptt_held {
            self.ptt_held = ptt;
            commands.push(CouchCommand::SetPushToTalk(ptt));
        }
        finish(full_output, commands)
    }

    fn effective_scale(&self, scale_factor: f32) -> f32 {
        let base = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        base * self.scale_mode.factor()
    }

    fn raw_input(&mut self, viewport_px: (u32, u32), scale_factor: f32) -> (egui::RawInput, f32) {
        let scale = self.effective_scale(scale_factor);
        let size = Vec2::new(viewport_px.0.max(1) as f32, viewport_px.1.max(1) as f32) / scale;
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(self.started.elapsed().as_secs_f64()),
            events: std::mem::take(&mut self.events),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(scale);
        (raw, scale)
    }

    /// See [`Overlay::prepare_gpu_frame`].
    #[cfg(feature = "wgpu-renderer")]
    pub fn prepare_gpu_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface_format: wgpu::TextureFormat,
        full_output: egui::FullOutput,
        screen_size_px: (u32, u32),
    ) -> PreparedOverlayPaint {
        self.painter
            .prepare_gpu_frame(device, queue, surface_format, full_output, screen_size_px)
    }

    /// Draw over the existing target contents (`LoadOp::Load`). The home view
    /// covers the whole window, so it needs no prior clear.
    #[cfg(feature = "wgpu-renderer")]
    pub fn encode_gpu_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        prepared: &PreparedOverlayPaint,
    ) {
        self.painter
            .encode_gpu_frame(device, queue, encoder, target, prepared);
    }

    #[cfg(feature = "wgpu-renderer")]
    pub fn finish_gpu_frame(&mut self, prepared: PreparedOverlayPaint) {
        self.painter.finish_gpu_frame(prepared);
    }
}

#[derive(Clone, Copy)]
enum HarvestBounds {
    Any,
    Rect(Rect),
    /// Confines harvesting to a modal/drawer column horizontally while keeping
    /// vertically scrolled offscreen controls eligible for focus traversal.
    HorizontalSpan { left: f32, right: f32 },
}

impl HarvestBounds {
    fn contains(self, pos: Pos2) -> bool {
        match self {
            Self::Any => true,
            Self::Rect(limit) => limit.contains(pos),
            Self::HorizontalSpan { left, right } => pos.x >= left && pos.x <= right,
        }
    }
}

fn harvest_focus_zone_from_pass(
    ctx: &egui::Context,
    zone_id: FocusZoneId,
    layout: ZoneLayout,
    bounds: HarvestBounds,
    layer_filter: Option<egui::LayerId>,
) -> (FocusZone, Option<egui::Id>) {
    let mut zone = FocusZone::new(zone_id).with_layout(layout);
    let mut hovered_id = None;
    let pointer_pos = ctx.input(|i| i.pointer.latest_pos());
    let mut candidates: Vec<(egui::Order, i32, i32, egui::Id, Rect, Rect, bool)> = Vec::new();

    ctx.viewport(|vp| {
        for (&layer_id, widgets) in vp.prev_pass.widgets.layers() {
            if let Some(required) = layer_filter {
                if layer_id != required {
                    continue;
                }
            }
            for w in widgets {
                if !w.enabled || !w.sense.is_focusable() || !w.rect.is_positive() {
                    continue;
                }
                if !bounds.contains(w.rect.center()) {
                    continue;
                }
                let is_text = vp
                    .prev_pass
                    .widgets
                    .info(w.id)
                    .is_some_and(|info| matches!(info.typ, egui::WidgetType::TextEdit));
                candidates.push((
                    layer_id.order,
                    (w.rect.min.y * 10.0).round() as i32,
                    (w.rect.min.x * 10.0).round() as i32,
                    w.id,
                    w.rect,
                    w.interact_rect,
                    is_text,
                ));
            }
        }
    });

    // Deterministic ordering independent of HashMap layer iteration order.
    candidates.sort_by_key(|&(order, y, x, _, _, _, _)| (order, y, x));

    let mut seen: Vec<egui::Id> = Vec::with_capacity(candidates.len());
    for (_, _, _, id, rect, interact_rect, is_text) in candidates {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        if is_text {
            zone.register_text_edit_with_rect(id, true, rect);
        } else {
            zone.register_enabled_with_rect(id, true, rect);
        }
        if let Some(pos) = pointer_pos {
            if interact_rect.contains(pos) {
                hovered_id = Some(id);
            }
        }
    }

    (zone, hovered_id)
}

fn quick_subview_zone_id(subview: QuickSubview) -> FocusZoneId {
    match subview {
        QuickSubview::Root => FocusZoneId::QUICK_ROOT,
        QuickSubview::SaveStates => FocusZoneId::SAVES,
        QuickSubview::Display => FocusZoneId::ENHANCEMENTS,
        QuickSubview::Audio => FocusZoneId::ENHANCEMENTS,
        QuickSubview::Controls => FocusZoneId::CONTROLLERS,
        QuickSubview::Cheats => FocusZoneId::QUICK_MODS,
        QuickSubview::OnlineRoom => FocusZoneId::QUICK_ROOM,
    }
}

fn quick_subview_index(subview: QuickSubview) -> u8 {
    match subview {
        QuickSubview::Root => 0,
        QuickSubview::SaveStates => 1,
        QuickSubview::Display => 2,
        QuickSubview::Audio => 3,
        QuickSubview::Controls => 4,
        QuickSubview::Cheats => 5,
        QuickSubview::OnlineRoom => 6,
    }
}

#[cfg(feature = "winit")]
fn is_shell_function_key(key: &winit::keyboard::Key) -> bool {
    use winit::keyboard::{Key, NamedKey};
    matches!(
        key,
        Key::Named(
            NamedKey::F1
                | NamedKey::F2
                | NamedKey::F3
                | NamedKey::F4
                | NamedKey::F5
                | NamedKey::F6
                | NamedKey::F7
                | NamedKey::F8
                | NamedKey::F9
                | NamedKey::F10
                | NamedKey::F11
                | NamedKey::F12
        )
    )
}

fn finish(full_output: egui::FullOutput, commands: Vec<CouchCommand>) -> CouchFrame {
    let delay = full_output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
    let needs_immediate_repaint = delay.is_zero();
    let repaint_after = (!delay.is_zero() && delay < std::time::Duration::from_secs(3600))
        .then_some(delay);
    CouchFrame {
        full_output,
        commands,
        needs_immediate_repaint,
        repaint_after,
    }
}

fn points(rect: ViewportRect, scale: f32) -> Rect {
    Rect::from_min_size(
        Pos2::new(rect.x as f32, rect.y as f32) / scale,
        Vec2::new(rect.width as f32, rect.height as f32) / scale,
    )
}

fn is_rom_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ROM_EXTENSIONS
                .iter()
                .any(|rom| ext.eq_ignore_ascii_case(rom))
        })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod dual_input_nav_tests {
    use super::*;
    use crate::couch::model::{
        ChatLine, CouchGame, CouchPort, FtueState, LaunchRoute, ModProfilePreviewUi, NativeStatus,
        PortOccupant, RoomInfo,
    };

    const VP: (u32, u32) = (1600, 900);

    const SAMPLE_GAMES: [CouchGame<'static>; 2] = [
        CouchGame {
            id: "alpenglow",
            title: "Alpenglow GP",
            raw_title: None,
            genre: Some("Racing"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("NTSC"),
            disambiguator: None,
            content_hash: "aa01",
            native: NativeStatus::InstantReady,
            native_elapsed: None,
            recent: true,
            available: true,
            launch_route: LaunchRoute::Unknown,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
        CouchGame {
            id: "starlight",
            title: "Starlight Harbor",
            raw_title: None,
            genre: Some("Puzzle"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("NTSC"),
            disambiguator: None,
            content_hash: "bb02",
            native: NativeStatus::InstantReady,
            native_elapsed: None,
            recent: false,
            available: true,
            launch_route: LaunchRoute::Unknown,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        },
    ];

    fn sample_home(glyph_set: InputGlyphSet) -> CouchHomeSnapshot<'static> {
        CouchHomeSnapshot {
            games: &SAMPLE_GAMES,
            glyph_set,
            ports: [
                CouchPort {
                    occupant: PortOccupant::Local,
                    name: "Player 1",
                    ready: true,
                    speaking: false,
                    ping_ms: None,
                },
                CouchPort::default(),
                CouchPort::default(),
                CouchPort::default(),
            ],
            ..CouchHomeSnapshot::default()
        }
    }

    fn sample_game(glyph_set: InputGlyphSet) -> GameSnapshot<'static> {
        GameSnapshot {
            game_title: Some("Alpenglow GP"),
            glyph_set,
            room: Some(RoomInfo {
                code: "ABCDEF",
                ..RoomInfo::default()
            }),
            chat: &[ChatLine {
                author: "Host",
                text: "ready up",
                seat: Some(1),
                received_at_unix_secs: 0,
            }],
            ..GameSnapshot::default()
        }
    }

    fn step_home(ui: &mut CouchUi, snap: &CouchHomeSnapshot<'_>) -> CouchFrame {
        let mut first = ui.run_home(VP, 1.0, snap);
        first.full_output.textures_delta.clear();
        let mut frame = ui.run_home(VP, 1.0, snap);
        frame.full_output.textures_delta.clear();
        frame.commands.splice(0..0, first.commands);
        frame
    }

    fn step_game(ui: &mut CouchUi, snap: &GameSnapshot<'_>) -> CouchFrame {
        let mut first = ui.run_game(VP, 1.0, snap);
        first.full_output.textures_delta.clear();
        let mut frame = ui.run_game(VP, 1.0, snap);
        frame.full_output.textures_delta.clear();
        frame.commands.splice(0..0, first.commands);
        frame
    }

    fn focused_rect(ui: &CouchUi) -> Option<Rect> {
        ui.context()
            .memory(|m| m.focused())
            .and_then(|id| ui.context().read_response(id))
            .map(|resp| resp.rect)
    }

    #[test]
    fn pure_gamepad_traversal_covers_ftue_join_modal_home_tabs_and_all_quick_subviews() {
        let mut ui = CouchUi::new();

        // 1. FTUE onboarding: directional & tab nav stay trapped safely inside FTUE;
        //    Back / Skip emits SkipFtue without switching Home tabs behind it.
        let mut ftue_snap = sample_home(InputGlyphSet::ClassicSixButton);
        ftue_snap.ftue = Some(FtueState {
            auto_fetch_art: true,
            has_analog_stick: false,
            visible: true,
            completed: false,
            indexed_game_count: 0,
            pad_preview: None,
            auto_save_on_exit: true,
            glyph_set: InputGlyphSet::ClassicSixButton,
        });
        step_home(&mut ui, &ftue_snap);
        assert!(ui.ftue_active());
        assert!(ui.ui_owns_input());
        assert_eq!(ui.active_glyph_set(), InputGlyphSet::ClassicSixButton);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::Library);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert_eq!(
            step_home(&mut ui, &ftue_snap).commands,
            [CouchCommand::SkipFtue]
        );

        // 2. Join Modal: consumes LB/RB without switching Home tabs; Back emits CloseJoinModal.
        let mut modal_snap = sample_home(InputGlyphSet::StandardAbxy);
        modal_snap.join_modal_open = true;
        step_home(&mut ui, &modal_snap);
        assert!(ui.join_modal_open());
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::Library);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert_eq!(
            step_home(&mut ui, &modal_snap).commands,
            [CouchCommand::CloseJoinModal]
        );

        // 3. Mod profile preview modal: Back dismisses cleanly, LB/RB do not leak.
        let mut mod_snap = sample_home(InputGlyphSet::ShapeButtons);
        mod_snap.mod_profile_preview = Some(ModProfilePreviewUi {
            profile_id: "profile-1",
            ..ModProfilePreviewUi::default()
        });
        step_home(&mut ui, &mod_snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::Library);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert_eq!(
            step_home(&mut ui, &mod_snap).commands,
            [CouchCommand::DismissModProfilePreview]
        );

        // 4. Home Library LB/RB cycles dynamic filters; Online/Settings/AddRom tabs switch & Back unwinds cleanly.
        let mut room_snap = sample_home(InputGlyphSet::StandardAbxy);
        room_snap.room = Some(RoomInfo {
            code: "ROOM42",
            ..RoomInfo::default()
        });
        step_home(&mut ui, &room_snap);
        // In Library, LB/RB cycles All -> Favorites -> Puzzle -> Racing -> All.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::Library);
        assert_eq!(
            ui.home.filter,
            crate::couch::home::LibraryFilter::Favorites
        );
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(
            ui.home.filter,
            crate::couch::home::LibraryFilter::Genre("Puzzle".to_owned())
        );
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert_eq!(ui.home.filter, crate::couch::home::LibraryFilter::All);

        // In an active room lobby, RB sends Quick Chat instead of switching tabs away.
        ui.select_home_tab(HomeTab::Multiplayer);
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
        step_home(&mut ui, &room_snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
        assert_eq!(
            step_home(&mut ui, &room_snap).commands,
            [CouchCommand::SendChat("Ready!".into())]
        );

        // Outside a room (Online Lobby browser), RB switches to Settings -> AddRom, Back returns to Library.
        let lobby_snap = sample_home(InputGlyphSet::StandardAbxy);
        step_home(&mut ui, &lobby_snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::Settings);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::AddRom);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert_eq!(ui.home_tab(), HomeTab::Library);

        // 5. In-game Floating Quick Drawer: LB/RB cycle all 7 sub-views, B returns
        //    from any sub-view to Root, and a second B closes Quick Drawer cleanly
        //    while restoring FocusViewScope::DockedDrawer.
        let game_snap = sample_game(InputGlyphSet::ClassicSixButton);
        ui.set_drawer_open(false);
        step_game(&mut ui, &game_snap);
        ui.set_quick_drawer_open(true);
        step_game(&mut ui, &game_snap);
        assert!(ui.quick_drawer_open());
        assert!(!ui.in_quick_subview());

        for expected_subview in 1..QUICK_SUBVIEWS.len() {
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
            step_game(&mut ui, &game_snap);
            assert!(
                ui.in_quick_subview(),
                "NextTab step {expected_subview} should enter a Quick Drawer sub-view"
            );
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
            step_game(&mut ui, &game_snap);
        }
        // One more NextTab wraps cleanly back to Root.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        step_game(&mut ui, &game_snap);
        assert!(!ui.in_quick_subview());

        // Enter a sub-view via PrevTab, unwind with two B presses, and confirm
        // modal stack restored DockedDrawer cleanly.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        assert!(ui.in_quick_subview());
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert!(ui.quick_drawer_open());
        assert!(!ui.in_quick_subview());
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert!(!ui.quick_drawer_open());
        assert_eq!(
            ui.focus_graph().active_scope(),
            Some(FocusViewScope::DockedDrawer),
            "closing Quick Drawer after cycling sub-views must restore DockedDrawer scope"
        );
    }

    #[test]
    fn mod_preview_traps_focus_inside_modal_body_never_escaping_to_top_or_couch_bar() {
        let mut ui = CouchUi::new();
        let mut snap = sample_home(InputGlyphSet::StandardAbxy);
        snap.mod_profile_preview = Some(ModProfilePreviewUi {
            profile_id: "isolated-preview",
            source_summary: "base.z64",
            derived_summary: "derived.z64",
            receipt_prefix: "abcd1234",
            sim_policy_prefix: "ef567890",
            effects_summary: "Visual adjustments",
            permissions_summary: "Read-only",
            save_location: "/saves/isolated",
            ..ModProfilePreviewUi::default()
        });
        step_home(&mut ui, &snap);

        assert!(
            !ui.focus_graph().zones().is_empty(),
            "live FocusGraph must harvest Mod Preview controls"
        );
        let body_top = HOME_TOP_BAR_PT;
        let body_bottom = VP.1 as f32 - HOME_COUCH_BAR_PT;

        // Walk forward and backward across 20 steps: focus must NEVER escape
        // into Home's top-bar tabs (y < 56) or bottom couch bar (y > 842).
        for step in 0..20 {
            let dir = if step < 10 {
                GamepadNavEvent::Right
            } else {
                GamepadNavEvent::Left
            };
            assert!(ui.handle_gamepad_nav(dir));
            step_home(&mut ui, &snap);
            let rect = focused_rect(&ui).expect("Mod Preview must hold an active focused control");
            assert!(
                rect.center().y >= body_top && rect.center().y <= body_bottom,
                "step {step}: focus escaped Mod Preview into {rect:?} (allowed y in {body_top}..={body_bottom})"
            );
        }
    }

    #[test]
    fn join_modal_disables_underlying_home_so_focus_cannot_escape_underneath() {
        let mut ui = CouchUi::new();
        let mut snap = sample_home(InputGlyphSet::StandardAbxy);
        snap.join_modal_open = true;
        step_home(&mut ui, &snap);

        let modal_layer = ui
            .last_join_modal_layer
            .expect("Join Modal foreground layer must be recorded");
        assert!(
            !ui.focus_graph().zones().is_empty(),
            "live FocusGraph must harvest real Join Modal controls"
        );
        let modal_zone_ids: Vec<egui::Id> = ui
            .focus_graph()
            .zones()
            .iter()
            .flat_map(|z| z.enabled_controls().map(|c| c.id))
            .collect();
        assert!(
            !modal_zone_ids.is_empty(),
            "Join Modal must expose enabled focusable controls"
        );

        // Compute centered modal card bounds matching join_modal::draw.
        let screen = ui.context().content_rect();
        let modal_rect = Rect::from_center_size(
            screen.center(),
            Vec2::new(
                (screen.width() - 32.0)
                    .min(620.0)
                    .max(320.0)
                    .min(screen.width()),
                (screen.height() - 32.0)
                    .min(680.0)
                    .max(260.0)
                    .min(screen.height()),
            ),
        );

        let mut observed_focused_steps = 0usize;
        for step in 0..16 {
            let dir = if step < 8 {
                GamepadNavEvent::Down
            } else {
                GamepadNavEvent::Up
            };
            assert!(ui.handle_gamepad_nav(dir));
            step_home(&mut ui, &snap);
            if let Some(focused_id) = ui.context().memory(|m| m.focused()) {
                observed_focused_steps += 1;
                let resp = ui
                    .context()
                    .read_response(focused_id)
                    .expect("focused Join Modal control must have a response");
                assert_eq!(
                    resp.layer_id, modal_layer,
                    "step {step}: focus escaped Join Modal foreground layer into {:?}",
                    resp.layer_id
                );
                assert!(
                    modal_rect.contains(resp.rect.center()),
                    "step {step}: focus landed outside Join Modal card ({modal_rect:?}) at {:?}",
                    resp.rect
                );
                assert!(
                    modal_zone_ids.contains(&focused_id),
                    "step {step}: focus landed on non-modal widget {focused_id:?}"
                );
            }
        }
        assert!(
            observed_focused_steps > 0,
            "Join Modal navigation must actively focus modal controls"
        );
    }

    #[test]
    fn quick_drawer_traps_focus_inside_floating_panel_even_when_docked_drawer_is_open() {
        let mut ui = CouchUi::new();
        let snap = sample_game(InputGlyphSet::StandardAbxy);
        // Opening via either compatibility shim or quick drawer opens the single
        // overlaid 320px right-edge Command Rail without spawning a second drawer.
        ui.set_drawer_open(true);
        ui.set_quick_drawer_open(true);
        step_game(&mut ui, &snap);

        assert!(!ui.drawer_open());
        let quick_rect = ui.last_quick_rect.expect("Command Rail rect cached");
        // Default Couch (1.25x) scale on 1600x900 yields 1280x720 logical.
        assert_eq!(quick_rect.left(), 960.0);
        assert_eq!(quick_rect.right(), 1280.0);
        assert_eq!(quick_rect.width(), 320.0);
        assert!(
            !ui.focus_graph().zones().is_empty(),
            "live FocusGraph must harvest Command Rail controls"
        );

        // Step forward 24 times and backward 24 times: every focused widget must
        // remain strictly inside `quick_rect` and never jump into docked chat/tabs.
        let mut observed_focused_steps = 0usize;
        for step in 0..48 {
            let dir = if step < 24 {
                GamepadNavEvent::Down
            } else {
                GamepadNavEvent::Up
            };
            assert!(ui.handle_gamepad_nav(dir));
            step_game(&mut ui, &snap);
            if let Some(rect) = focused_rect(&ui) {
                observed_focused_steps += 1;
                assert!(
                    quick_rect.contains(rect.center()),
                    "step {step}: focus escaped Quick Drawer ({quick_rect:?}) into docked widget at {rect:?}"
                );
            }
        }
        assert!(
            observed_focused_steps > 0,
            "Quick Drawer focus trap test must observe active focus inside Quick Drawer"
        );
    }

    #[test]
    fn quick_drawer_cycles_enhancements_controllers_and_saves_with_focus_and_pure_glyphs() {
        use crate::couch::model::{
            ControllerPreset, ControllerStudioState, EnhancementsState, FeatureAvailability,
            LivePadPreview, SaveStates, SaveStatesAvailability, SlotCardState, StateSlot,
        };

        let mut ui = CouchUi::new();
        let bindings = [(crate::model::N64Button::A, "South")];
        let snap = GameSnapshot {
            game_title: Some("Alpenglow GP"),
            glyph_set: InputGlyphSet::ShapeButtons,
            auto_save_enabled: true,
            auto_save_card: Some(SlotCardState::Empty),
            save_states: Some(SaveStates {
                availability: SaveStatesAvailability::Available,
                active: StateSlot::One,
                cards: [SlotCardState::Empty; 4],
                ..SaveStates::default()
            }),
            enhancements: Some(EnhancementsState {
                studio_monitor_crt_availability: FeatureAvailability::Available,
                ..EnhancementsState::default()
            }),
            controller_studio: Some(ControllerStudioState {
                pad_preview: LivePadPreview {
                    device_name: "Test Pad",
                    connected: true,
                    preset: ControllerPreset::ModernDualStick,
                    ..LivePadPreview::default()
                },
                active_preset: ControllerPreset::ModernDualStick,
                deadzone_percent: 15,
                bindings: &bindings,
                rumble_enabled: true,
                glyph_set: InputGlyphSet::ShapeButtons,
                ..ControllerStudioState::default()
            }),
            ..GameSnapshot::default()
        };

        ui.set_drawer_open(false);
        step_game(&mut ui, &snap);
        ui.set_quick_drawer_open(true);
        step_game(&mut ui, &snap);
        assert!(ui.quick_drawer_open());
        assert!(ui.ui_owns_input());
        assert_eq!(ui.active_glyph_set(), InputGlyphSet::ShapeButtons);

        // Cycle Root -> SaveStates -> Display -> Audio -> Controls
        // verifying live focusable controls in each subview stay trapped inside Command Rail.
        let expected_zones = [
            FocusZoneId::SAVES,
            FocusZoneId::ENHANCEMENTS,
            FocusZoneId::ENHANCEMENTS,
            FocusZoneId::CONTROLLERS,
        ];
        for expected_zone in expected_zones {
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
            step_game(&mut ui, &snap);
            assert!(ui.in_quick_subview());
            assert!(ui.ui_owns_input());
            let quick_rect = ui.last_quick_rect.expect("Quick Drawer rect cached");
            assert_eq!(
                ui.focus_graph().zones().first().map(|z| z.id()),
                Some(expected_zone),
                "expected active focus zone {expected_zone:?}"
            );
            let mut focused_in_subview = 0usize;
            for _ in 0..6 {
                assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
                step_game(&mut ui, &snap);
                if let Some(rect) = focused_rect(&ui) {
                    focused_in_subview += 1;
                    assert!(
                        quick_rect.contains(rect.center()),
                        "focus escaped Quick Drawer subview {expected_zone:?} to {rect:?}"
                    );
                }
            }
            assert!(
                focused_in_subview > 0,
                "subview {expected_zone:?} must hold live focus across directional steps"
            );
        }

        // Back unwinds subview -> Root, second Back closes Quick Drawer cleanly.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        step_game(&mut ui, &snap);
        assert!(ui.quick_drawer_open());
        assert!(!ui.in_quick_subview());
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        step_game(&mut ui, &snap);
        assert!(!ui.quick_drawer_open());
        assert!(!ui.ui_owns_input());
    }

    #[test]
    fn pointer_motion_and_gamepad_nav_handoff_preserves_anchor_and_switches_glyph_sets() {
        let mut ui = CouchUi::new();
        let all_pad_sets = [
            InputGlyphSet::StandardAbxy,
            InputGlyphSet::ShapeButtons,
            InputGlyphSet::ClassicSixButton,
        ];

        for (idx, pad_set) in all_pad_sets.into_iter().enumerate() {
            let snap = sample_home(pad_set);
            step_home(&mut ui, &snap);
            assert_eq!(ui.active_glyph_set(), pad_set);

            // Step onto a non-TextEdit button deeper than the very first top-bar control.
            let mut first_id = None;
            let mut anchor_id = None;
            for step in 0..8 {
                assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
                step_home(&mut ui, &snap);
                let cur = ui.context().memory(|m| m.focused());
                if step == 0 {
                    first_id = cur;
                }
                if step >= 2 && cur.is_some() && cur != first_id && !ui.wants_keyboard_input() {
                    anchor_id = cur;
                    break;
                }
            }
            assert!(ui.is_focus_ring_visible());
            assert_eq!(ui.focus_input_mode(), FocusInputMode::Directional);
            assert_eq!(ui.active_glyph_set(), pad_set);
            assert!(anchor_id.is_some(), "expected a non-TextEdit anchor deeper than first control");
            assert_ne!(anchor_id, first_id, "must move deeper than the first control");

            // Real pointer motion over empty space suppresses stale focus ring &
            // switches to KeyboardMouse while remembering `anchor_id`.
            let moved_pos = Pos2::new(240.0 + idx as f32 * 40.0, 180.0);
            ui.push_event(egui::Event::PointerMoved(moved_pos));
            step_home(&mut ui, &snap);
            assert!(!ui.is_focus_ring_visible());
            assert_eq!(ui.focus_input_mode(), FocusInputMode::Pointer);
            assert_eq!(ui.active_glyph_set(), InputGlyphSet::KeyboardMouse);
            assert_eq!(
                ui.context().memory(|m| m.focused()),
                None,
                "pointer motion must suppress stale directional focus ring"
            );

            // Resuming gamepad nav restores focus ring & pad glyph set and
            // continues from the remembered anchor rather than snapping to top bar.
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
            step_home(&mut ui, &snap);
            assert!(ui.is_focus_ring_visible());
            assert_eq!(ui.focus_input_mode(), FocusInputMode::Directional);
            assert_eq!(ui.active_glyph_set(), pad_set);
            let resumed = ui.context().memory(|m| m.focused());
            assert!(resumed.is_some());
            assert_ne!(
                resumed, first_id,
                "resuming directional input after pointer move must not snap back to the first top-bar control"
            );

            // Sub-threshold pointer jitter does not break directional focus mode.
            ui.push_event(egui::Event::PointerMoved(Pos2::new(
                moved_pos.x + 0.5,
                moved_pos.y + 0.5,
            )));
            assert!(ui.is_focus_ring_visible());
            assert_eq!(ui.active_glyph_set(), pad_set);
        }
    }

    #[test]
    fn pure_keyboard_nav_unwinds_quick_drawer_subviews_and_blocks_gameplay_keys() {
        let mut ui = CouchUi::new();
        let snap = sample_game(InputGlyphSet::KeyboardMouse);
        ui.set_drawer_open(false);
        step_game(&mut ui, &snap);
        ui.set_quick_drawer_open(true);
        step_game(&mut ui, &snap);

        // Simulate pure-keyboard traversal via handle_nav_internal(..., false).
        assert!(ui.handle_nav_internal(GamepadNavEvent::NextTab, false));
        assert!(ui.in_quick_subview());
        assert_eq!(ui.active_glyph_set(), InputGlyphSet::KeyboardMouse);
        assert!(ui.is_focus_ring_visible());
        assert!(ui.ui_owns_input());

        // First Esc/Back unwinds sub-view back to Quick Drawer Root.
        assert!(ui.handle_nav_internal(GamepadNavEvent::Back, false));
        assert!(ui.quick_drawer_open());
        assert!(!ui.in_quick_subview());

        // Second Esc/Back closes Quick Drawer cleanly and restores DockedDrawer scope.
        assert!(ui.handle_nav_internal(GamepadNavEvent::Back, false));
        assert!(!ui.quick_drawer_open());
        assert!(!ui.ui_owns_input());
        assert_eq!(
            ui.focus_graph().active_scope(),
            Some(FocusViewScope::DockedDrawer)
        );
    }

    #[cfg(feature = "winit")]
    #[test]
    fn shell_function_keys_pass_through_while_gameplay_and_nav_keys_do_not() {
        use winit::keyboard::{Key, NamedKey};

        for fk in [
            NamedKey::F1,
            NamedKey::F2,
            NamedKey::F3,
            NamedKey::F5,
            NamedKey::F9,
            NamedKey::F11,
            NamedKey::F12,
        ] {
            assert!(is_shell_function_key(&Key::Named(fk)), "{fk:?}");
        }
        for non_fk in [
            Key::Named(NamedKey::ArrowUp),
            Key::Named(NamedKey::ArrowDown),
            Key::Named(NamedKey::Enter),
            Key::Named(NamedKey::Escape),
            Key::Named(NamedKey::Tab),
            Key::Character("x".into()),
        ] {
            assert!(!is_shell_function_key(&non_fk), "{non_fk:?}");
        }
    }

    #[test]
    fn free_games_ftux_and_library_ui_transitions_stay_opt_in_and_trap_modal_focus() {
        use crate::couch::model::{
            HomebrewCatalogState, HomebrewGameItem, HomebrewInstallStatus, HomebrewShelfUi,
        };

        let find_label = |frame: &CouchFrame, text: &str| -> Option<Pos2> {
            frame.full_output.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.visual_bounding_rect().center())
                }
                _ => None,
            })
        };
        let click = |ui: &mut CouchUi, pos: Pos2| {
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

        // 1. Zero-ROM FTUX exposes "Try Free Open-Source Games" without issuing any command at startup.
        let mut ui = CouchUi::new();
        let ftue_snap = CouchHomeSnapshot {
            games: &[],
            ftue: Some(FtueState {
                visible: true,
                completed: false,
                indexed_game_count: 0,
                ..FtueState::default()
            }),
            homebrew: Some(HomebrewShelfUi {
                open: false,
                catalog: HomebrewCatalogState::Idle,
                entries: &[],
                busy_id: None,
                notice: None,
            }),
            ..CouchHomeSnapshot::default()
        };
        let frame = step_home(&mut ui, &ftue_snap);
        assert!(frame.commands.is_empty(), "startup must emit zero network commands");
        assert!(!ui.free_games_modal_open());
        let try_pos = find_label(&frame, "Try Free Open-Source Games")
            .expect("zero-ROM FTUX should offer Try Free Open-Source Games");
        click(&mut ui, try_pos);
        assert_eq!(step_home(&mut ui, &ftue_snap).commands, [CouchCommand::OpenFreeGames]);

        // 2. Open Free Games modal above FTUX: traps focus, Back closes without leaking to FTUE/Home.
        let items = [HomebrewGameItem {
            id: "demo-kart",
            title: "Demo Kart",
            author: "alice",
            genre: "Kart Racing",
            license: "MIT",
            summary: Some("Curated racer."),
            size_bytes: 1024 * 1024,
            format: "z64",
            status: HomebrewInstallStatus::Available,
            cover: None,
        }];
        let modal_snap = CouchHomeSnapshot {
            homebrew: Some(HomebrewShelfUi {
                open: true,
                catalog: HomebrewCatalogState::Ready,
                entries: &items,
                busy_id: None,
                notice: None,
            }),
            ..ftue_snap.clone()
        };
        let frame = step_home(&mut ui, &modal_snap);
        assert!(ui.free_games_modal_open());
        assert!(ui.ui_owns_input());
        assert_eq!(
            ui.focus_graph().active_scope(),
            Some(FocusViewScope::FreeGamesModal)
        );
        assert!(find_label(&frame, "Demo Kart").is_some());
        assert!(find_label(&frame, "MIT").is_some());

        // Gamepad NextTab stays trapped inside modal; Back emits CloseFreeGames.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::Library);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert_eq!(
            step_home(&mut ui, &modal_snap).commands,
            [CouchCommand::CloseFreeGames]
        );

        // 3. Installed card inside FTUX emits CloseFreeGames + CompleteFtue + Play.
        let installed_items = [HomebrewGameItem {
            status: HomebrewInstallStatus::Installed {
                shelf_game_id: "/roms/Demo Kart.z64",
            },
            ..items[0]
        }];
        let installed_snap = CouchHomeSnapshot {
            homebrew: Some(HomebrewShelfUi {
                open: true,
                catalog: HomebrewCatalogState::Ready,
                entries: &installed_items,
                busy_id: None,
                notice: None,
            }),
            ..ftue_snap
        };
        let frame = step_home(&mut ui, &installed_snap);
        let play_pos = find_label(&frame, "Play").expect("installed card must show Play");
        click(&mut ui, play_pos);
        assert_eq!(
            step_home(&mut ui, &installed_snap).commands,
            [
                CouchCommand::CloseFreeGames,
                CouchCommand::CompleteFtue,
                CouchCommand::Play {
                    id: "/roms/Demo Kart.z64".into()
                }
            ]
        );

        // 4. Top bar always exposes "Free Games" tab and emits OpenFreeGames.
        let mut lib_snap = sample_home(InputGlyphSet::KeyboardMouse);
        lib_snap.homebrew = Some(HomebrewShelfUi {
            open: false,
            catalog: HomebrewCatalogState::Idle,
            entries: &[],
            busy_id: None,
            notice: None,
        });
        let frame = step_home(&mut ui, &lib_snap);
        assert!(!ui.free_games_modal_open());
        let btn_pos = find_label(&frame, "Free Games")
            .expect("Top bar must expose Free Games tab");
        click(&mut ui, btn_pos);
        assert_eq!(
            step_home(&mut ui, &lib_snap).commands,
            [CouchCommand::OpenFreeGames]
        );
    }

    #[test]
    fn b8_gamepad_nav_while_controls_open_never_switches_tabs_or_launches_game() {
        let mut ui = CouchUi::new();
        ui.select_home_tab(HomeTab::Settings);
        ui.set_controls_open(true);
        let snap = sample_home(InputGlyphSet::ShapeButtons);
        let _ = step_home(&mut ui, &snap);

        // Pressing LB/RB + A with Controls open must stay trapped inside Controls
        // and NEVER switch HomeTab to Library or emit Play / ColdBoot.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let frame = step_home(&mut ui, &snap);
        assert_eq!(ui.home_tab(), HomeTab::Settings);
        assert!(ui.controls_open());
        assert!(
            !frame
                .commands
                .iter()
                .any(|c| matches!(c, CouchCommand::Play { .. } | CouchCommand::ColdBoot { .. })),
            "LB/RB + A while Controls is open must never launch a game behind it: {:?}",
            frame.commands
        );

        // Back closes Controls cleanly back to Settings.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert!(!ui.controls_open());
    }

    #[test]
    fn n1_home_controls_initial_focus_and_down_activate_selects_classic_without_leaking() {
        let mut ui = CouchUi::new();
        ui.select_home_tab(HomeTab::Settings);
        ui.set_controls_open(true);

        let mut inspector = crate::controls::ControlsInspectorSnapshot::default();
        inspector.ports[0].connected = true;
        inspector.ports[0].detected_profile = crate::controls::ControllerProfile::PlayStation;
        inspector.ports[0].effective_profile = crate::controls::ControllerProfile::PlayStation;
        let mut snap = sample_home(InputGlyphSet::ShapeButtons);
        snap.controls_inspector = Some(inspector);

        // First frame places initial focus cleanly on `Modern` (inside CONTROLLERS),
        // NOT `< Settings`.
        let _ = step_home(&mut ui, &snap);
        assert!(
            ui.focus_graph()
                .zones()
                .iter()
                .any(|z| z.id() == FocusZoneId::CONTROLLERS),
            "Live focus graph must register FocusZoneId::CONTROLLERS while Controls is open"
        );

        // Down moves from Modern -> Classic, Activate (A) emits SelectControlPresetById("classic-wrestling").
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        let _ = step_home(&mut ui, &snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let frame = step_home(&mut ui, &snap);
        assert!(
            frame.commands.contains(&CouchCommand::SelectControlPresetById(
                crate::controls::BuiltInPreset::ClassicWrestling
                    .id()
                    .to_owned()
            )),
            "Down + A from Modern must select Classic; got {:?}",
            frame.commands
        );

        // B8 still holds: LB/RB + A never leaks to Home tabs or launches a game.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        assert_eq!(ui.home_tab(), HomeTab::Settings);
    }

    #[test]
    fn n3_gamepad_cancel_exits_change_button_back_to_main() {
        let mut ui = CouchUi::new();
        ui.select_home_tab(HomeTab::Settings);
        ui.set_controls_open(true);
        ui.controls_state_mut().screen = crate::controls::OnePadScreen::ChangeButton;
        ui.controls_state_mut().selected_physical = None;

        // Phase A: Circle / cancel_controls_physical_pick exits back to Main.
        assert!(ui.controls_wants_raw_input());
        assert!(ui.cancel_controls_physical_pick());
        assert_eq!(
            ui.controls_state_mut().screen,
            crate::controls::OnePadScreen::Main
        );

        // Also GamepadNavEvent::Back from Phase A exits back to Main.
        ui.controls_state_mut().screen = crate::controls::OnePadScreen::ChangeButton;
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        assert_eq!(
            ui.controls_state_mut().screen,
            crate::controls::OnePadScreen::Main
        );
    }

    #[test]
    fn r4_blocker4_left_scroll_follows_gamepad_focus_couch_and_tv() {
        let custom = [
            crate::controls::CustomPresetSummary {
                id: "a",
                name: "One",
                bind_count: 14,
                subtitle: "Custom",
            },
            crate::controls::CustomPresetSummary {
                id: "b",
                name: "Two",
                bind_count: 14,
                subtitle: "Custom",
            },
        ];
        let mut insp = crate::controls::ControlsInspectorSnapshot::default();
        insp.ports[0].connected = true;
        insp.ports[0].detected_profile = crate::controls::ControllerProfile::PlayStation;
        insp.ports[0].effective_profile = crate::controls::ControllerProfile::PlayStation;
        insp.custom_presets = &custom;
        let mut snap = sample_home(InputGlyphSet::ShapeButtons);
        snap.controls_inspector = Some(insp);

        for mode in [UiScaleMode::Couch, UiScaleMode::Tv] {
            for picker in [false, true] {
                let mut ui = CouchUi::new();
                ui.context().global_style_mut(|s| {
                    s.animation_time = 0.0;
                    s.scroll_animation = egui::style::ScrollAnimation::none();
                });
                ui.set_ui_scale_mode(mode);
                ui.select_home_tab(HomeTab::Settings);
                ui.set_controls_open(true);
                ui.controls_state_mut().profile_picker_open = picker;

                let settle = |ui: &mut CouchUi| {
                    for _ in 0..8 {
                        let mut f = ui.run_home((1280, 760), 1.0, &snap);
                        f.full_output.textures_delta.clear();
                    }
                };
                settle(&mut ui);
                let screen = ui.context().content_rect();

                for step_idx in 0..7 {
                    ui.handle_gamepad_nav(GamepadNavEvent::Down);
                    settle(&mut ui);
                    let focused = ui
                        .context()
                        .memory(|m| m.focused())
                        .expect("a controls widget must stay focused");
                    let resp = ui
                        .context()
                        .read_response(focused)
                        .expect("focused widget must have response geometry");
                    assert!(
                        resp.interact_rect.height() >= resp.rect.height() - 1.5,
                        "focused row clipped in scroll viewport at {mode:?} picker={picker} step={step_idx}: rect={:?} interact={:?} screen={:?}",
                        resp.rect,
                        resp.interact_rect,
                        screen
                    );
                    assert!(
                        resp.interact_rect.top() >= screen.top() - 1.0
                            && resp.interact_rect.bottom() <= screen.bottom() + 1.0,
                        "focused row escaped screen bounds at {mode:?} picker={picker} step={step_idx}: interact={:?} screen={:?}",
                        resp.interact_rect,
                        screen
                    );
                }
            }
        }
    }

    #[test]
    fn r4_cleanup3_change_button_phase_b_focuses_first_grid_button_and_a_assigns() {
        let mut insp = crate::controls::ControlsInspectorSnapshot::default();
        insp.ports[0].connected = true;
        insp.ports[0].detected_profile = crate::controls::ControllerProfile::PlayStation;
        insp.ports[0].effective_profile = crate::controls::ControllerProfile::PlayStation;
        let mut snap = sample_home(InputGlyphSet::ShapeButtons);
        snap.controls_inspector = Some(insp);

        for mode in [UiScaleMode::Couch, UiScaleMode::Tv] {
            let mut ui = CouchUi::new();
            ui.set_ui_scale_mode(mode);
            ui.select_home_tab(HomeTab::Settings);
            ui.set_controls_open(true);
            for _ in 0..3 {
                let mut f = ui.run_home((1280, 760), 1.0, &snap);
                f.full_output.textures_delta.clear();
            }
            ui.controls_state_mut().screen = crate::controls::OnePadScreen::ChangeButton;
            for _ in 0..3 {
                let mut f = ui.run_home((1280, 760), 1.0, &snap);
                f.full_output.textures_delta.clear();
            }
            assert!(ui.select_controls_physical_button(
                crate::controls::PhysicalButton::LeftTrigger
            ));
            for _ in 0..3 {
                let mut f = ui.run_home((1280, 760), 1.0, &snap);
                f.full_output.textures_delta.clear();
            }
            assert_eq!(
                ui.context().memory(|m| m.focused()),
                ui.controls_state_mut().target_grid_ids[0],
                "Phase B must focus the first 5x3 target grid button (A) at {mode:?}"
            );

            ui.handle_gamepad_nav(GamepadNavEvent::Activate);
            let mut cmds = Vec::new();
            for _ in 0..3 {
                let mut f = ui.run_home((1280, 760), 1.0, &snap);
                f.full_output.textures_delta.clear();
                cmds.extend(f.commands);
            }
            assert!(
                cmds.contains(&CouchCommand::SwapPhysicalPadButton {
                    port: 1,
                    physical: crate::controls::PhysicalButton::LeftTrigger,
                    target: Some(crate::N64Button::A),
                }),
                "pressing A in Phase B must assign to first grid button (A), got {cmds:?}"
            );
            assert_eq!(
                ui.controls_state_mut().screen,
                crate::controls::OnePadScreen::KeepLayout,
                "assigning in Phase B must transition to KeepLayout"
            );
        }
    }
}

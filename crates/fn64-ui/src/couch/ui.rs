//! [`CouchUi`]: input, frame, and paint state for all Couch views
//! (FTUE, Home Library, Join Modal, 4P Online Room, `Tab` Docked Drawer,
//! and Floating `F1` Quick Drawer with all sub-views).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Instant;

use egui::{Pos2, Rect, Vec2};

use super::drawer::{draw_quick_drawer, DrawerState, QuickSubview};
use super::focus::{
    FocusActivation, FocusBackOutcome, FocusControlKind, FocusDirection, FocusGraph,
    FocusInputMode, FocusViewScope, FocusZone, FocusZoneId, ZoneBoundary, ZoneLayout,
    SCROLL_INTO_VIEW_MARGIN_PT,
};
use super::ftue::FtueViewState;
use super::home::{draw_home, filtered_indices, resolve_selection, HomeState};
use super::layout::{compute_command_rail_rect, ViewportRect};
use super::model::{
    CouchCommand, CouchHomeSnapshot, DrawerTab, GameSnapshot, HomeTab, InputGlyphSet, Toast,
};
use super::theme::{apply_couch_theme, set_ctx_ui_scale_mode, UiScaleMode};
use super::widgets::draw_toast;
use crate::model::GamepadNavEvent;
use crate::overlay::Overlay;

#[cfg(feature = "wgpu-renderer")]
use crate::overlay::PreparedOverlayPaint;

/// ROM filename extensions accepted by drag-and-drop, case-insensitively.
pub const RAW_ROM_EXTENSIONS: [&str; 3] = ["z64", "n64", "v64"];
/// Candidate extensions. Archives require validation before display.
pub const ROM_EXTENSIONS: [&str; 4] = ["z64", "n64", "v64", "zip"];

/// Top bar, filter row, and launch dock heights matching `home.rs`, used to
/// partition Home focus zones without editing Home's layout module.
const HOME_TOP_BAR_PT: f32 = 56.0;
const HOME_TOP_BAR_COMPACT_PT: f32 = 46.0;
const HOME_FILTER_ROW_DESKTOP_PT: f32 = 50.0;
const HOME_FILTER_ROW_COMPACT_PT: f32 = 43.0;
const HOME_DOCK_DESKTOP_PT: f32 = 112.0;
const HOME_DOCK_COMPACT_PT: f32 = 88.0;
const HOME_COMPACT_WIDTH_PT: f32 = 960.0;
const HOME_COUCH_BAR_PT: f32 = 58.0;
const GAME_OPTIONS_POPOVER_LAYER_SALT: &str = "fn64-game-options-popover";
const ROOM_LEAVE_CONFIRM_LAYER_SALT: &str = "fn64-room-leave-confirm-layer";

/// Exclusive active input owner for [`CouchUi`], ordered from highest-priority
/// foreground modal down to base screens. Every gamepad/keyboard navigation
/// event is dispatched strictly to the single active layer so hidden screens
/// underneath can never receive leaked directional, tab, or confirm inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveInputLayer {
    GameplayPassthrough,
    QuickDrawer,
    DockedDrawer,
    ProfilePicker,
    RoomLeaveConfirm,
    FreeGamesModal,
    JoinModal,
    HomeLaunch,
    Ftue,
    ModPreview,
    GameSettings,
    ControlsInspector,
    BuildQueue,
    GameOptionsPopover,
    PopupMenu,
    HomeFreeGamesTab,
    HomeLibrary,
    HomeRoomLobby,
    HomeMultiplayerBrowser,
    HomeSettings,
    HomeAddRom,
}

/// Top-level Home navigation tabs cycled consistently by `L`/`R` (`PrevTab`/`NextTab`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HomeTopTab {
    Library,
    FreeGames,
    Online,
    Settings,
}

impl HomeTopTab {
    const CYCLE: [Self; 4] = [Self::Library, Self::FreeGames, Self::Online, Self::Settings];
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingEguiFocus {
    Request(egui::Id),
    Surrender,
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
    /// Cached foreground Leave Room confirmation modal layer id.
    last_room_leave_layer: Option<egui::LayerId>,
    /// Last logical screen rect painted on Home, used for spatial shelf -> filter handoff.
    last_home_screen_rect: Rect,
    /// Confirmation modal opened by `B`/`Esc` inside an active Online Room so
    /// pressing Back never silently abandons the room tab while seated.
    room_leave_confirm_open: bool,
    /// Last focused widget's `WidgetType` observed from `OutputEvent::FocusGained`
    /// (works in both debug and release builds where `prev_pass.widgets.info` is off).
    focused_widget_kind: Option<(egui::Id, FocusControlKind)>,
    /// Deferred focus change applied inside `ctx.run_ui` right after `begin_pass()`
    /// so egui reports `response.gained_focus() == true`, triggers `scroll_to_me`,
    /// and emits `OutputEvent::FocusGained(WidgetInfo)` in both debug and release builds.
    pending_egui_focus: Option<PendingEguiFocus>,
    /// True once an activation (`Key::Space`) has been queued for the current
    /// `pending_egui_focus` target and has not yet rendered. Subsequent nav events
    /// arriving in the same frame batch are queued in `deferred_nav_events` so
    /// a follow-up directional step can never retarget an earlier confirmation.
    pending_activation: bool,
    /// True once a pointer-to-gamepad hover handoff has queued deferred focus
    /// on a control whose `FocusControlKind` has not yet been reported via
    /// `OutputEvent::FocusGained` (for example a `SelectableLabel` in release
    /// builds). Any follow-up nav event in the same batch is deferred until the
    /// handoff frame renders so choice/slider routing sees the real widget kind.
    pending_focus_handoff: bool,
    /// Navigation events received after an activation or pointer handoff was
    /// already queued in the current input batch, tagged with the active input
    /// layer at receipt time so stale events are dropped if the layer changes.
    deferred_nav_events: VecDeque<(ActiveInputLayer, GamepadNavEvent, bool)>,
    /// Focus target that opened the active `egui::Popup` menu/dropdown so
    /// dismissing or choosing an item restores focus to the opener cleanly.
    popup_opener: Option<(FocusZoneId, egui::Id)>,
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
        let scale_mode = UiScaleMode::default();
        apply_couch_theme(painter.context());
        set_ctx_ui_scale_mode(painter.context(), scale_mode);
        Self {
            painter,
            view: View::Home,
            scale_mode,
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
            last_room_leave_layer: None,
            last_home_screen_rect: Rect::ZERO,
            room_leave_confirm_open: false,
            focused_widget_kind: None,
            pending_egui_focus: None,
            pending_activation: false,
            pending_focus_handoff: false,
            deferred_nav_events: VecDeque::new(),
            popup_opener: None,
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

    pub fn room_leave_confirm_open(&self) -> bool {
        self.room_leave_confirm_open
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
            || self.room_leave_confirm_open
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
        set_ctx_ui_scale_mode(self.context(), mode);
    }

    pub fn home_tab(&self) -> HomeTab {
        self.home.tab
    }

    pub fn select_home_tab(&mut self, tab: HomeTab) {
        self.home.build_queue_open = false;
        self.home.controls_open = false;
        self.home.controls_capture = None;
        if tab != HomeTab::Multiplayer {
            self.room_leave_confirm_open = false;
        }
        if self.home.tab != tab {
            self.home.tab = tab;
            self.popup_opener = None;
            self.deferred_nav_events.clear();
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
            self.popup_opener = None;
            self.deferred_nav_events.clear();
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
        if self.room_leave_confirm_open && self.in_room_lobby {
            self.focus
                .push_modal_scope(FocusViewScope::RoomLeaveConfirm);
            return;
        }
        if self.focus.active_scope() == Some(FocusViewScope::RoomLeaveConfirm) {
            self.focus.pop_modal_scope();
        }
        if self.free_games_modal_open && self.ftue_active {
            self.focus.push_modal_scope(FocusViewScope::FreeGamesModal);
            return;
        }
        if self.focus.active_scope() == Some(FocusViewScope::FreeGamesModal)
            && !self.free_games_modal_open
        {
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
        } else if self.game_settings_open {
            FocusViewScope::HomeGameSettings
        } else if self.home.controls_open {
            FocusViewScope::HomeControls
        } else if self.home.build_queue_open {
            FocusViewScope::HomeBuildQueue
        } else if self.free_games_modal_open {
            FocusViewScope::FreeGamesModal
        } else if self.home.tab == HomeTab::Library && self.home.options_open {
            FocusViewScope::HomeOptionsPopover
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
            if matches!(
                scope,
                FocusViewScope::HomeLaunch
                    | FocusViewScope::HomeGameSettings
                    | FocusViewScope::HomeModPreview
                    | FocusViewScope::HomeOptionsPopover
            ) {
                self.release_focus();
            }
        }
    }

    fn release_focus(&mut self) {
        self.saved_focus_anchor = None;
        self.focus_nav_sync_pending = false;
        self.pending_egui_focus = None;
        self.pending_activation = false;
        self.pending_focus_handoff = false;
        self.focused_widget_kind = None;
        self.focus.clear_active();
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
        self.popup_opener = None;
        self.deferred_nav_events.clear();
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

    fn active_input_layer(&self) -> ActiveInputLayer {
        if self.view == View::Game {
            if self.quick_drawer_open && egui::Popup::is_any_open(self.context()) {
                return ActiveInputLayer::PopupMenu;
            }
            return if self.quick_drawer_open {
                ActiveInputLayer::QuickDrawer
            } else if self.drawer_open {
                ActiveInputLayer::DockedDrawer
            } else {
                ActiveInputLayer::GameplayPassthrough
            };
        }
        if self.profile.is_some() {
            return ActiveInputLayer::ProfilePicker;
        }
        if self.room_leave_confirm_open && self.in_room_lobby && self.home.tab == HomeTab::Multiplayer {
            return ActiveInputLayer::RoomLeaveConfirm;
        }
        if self.ftue_active && self.free_games_modal_open {
            return ActiveInputLayer::FreeGamesModal;
        }
        if self.join_modal_open {
            return ActiveInputLayer::JoinModal;
        }
        if self.launching {
            return ActiveInputLayer::HomeLaunch;
        }
        if self.ftue_active {
            return ActiveInputLayer::Ftue;
        }
        if self.mod_preview_open {
            return ActiveInputLayer::ModPreview;
        }
        if egui::Popup::is_any_open(self.context()) {
            return ActiveInputLayer::PopupMenu;
        }
        if self.game_settings_open {
            return ActiveInputLayer::GameSettings;
        }
        if self.home.controls_open {
            return ActiveInputLayer::ControlsInspector;
        }
        if self.home.build_queue_open {
            return ActiveInputLayer::BuildQueue;
        }
        if self.free_games_modal_open {
            return ActiveInputLayer::HomeFreeGamesTab;
        }
        if self.home.tab == HomeTab::Library && self.home.options_open {
            return ActiveInputLayer::GameOptionsPopover;
        }
        match self.home.tab {
            HomeTab::Library => ActiveInputLayer::HomeLibrary,
            HomeTab::Multiplayer if self.in_room_lobby => ActiveInputLayer::HomeRoomLobby,
            HomeTab::Multiplayer => ActiveInputLayer::HomeMultiplayerBrowser,
            HomeTab::Settings => ActiveInputLayer::HomeSettings,
            HomeTab::AddRom => ActiveInputLayer::HomeAddRom,
        }
    }

    fn current_home_top_tab(&self) -> Option<HomeTopTab> {
        if self.free_games_modal_open && !self.ftue_active {
            return Some(HomeTopTab::FreeGames);
        }
        match self.home.tab {
            HomeTab::Library => Some(HomeTopTab::Library),
            HomeTab::Multiplayer => Some(HomeTopTab::Online),
            HomeTab::Settings => Some(HomeTopTab::Settings),
            HomeTab::AddRom => None,
        }
    }

    fn switch_home_top_tab(&mut self, target: HomeTopTab) {
        self.home.options_open = false;
        self.home.build_queue_open = false;
        self.home.controls_open = false;
        self.home.controls_capture = None;
        self.room_leave_confirm_open = false;
        self.popup_opener = None;
        self.deferred_nav_events.clear();
        self.release_focus();
        match target {
            HomeTopTab::FreeGames => {
                if !self.free_games_modal_open {
                    self.pending
                        .retain(|c| !matches!(c, CouchCommand::CloseFreeGames));
                    self.pending.push(CouchCommand::OpenFreeGames);
                    self.free_games_modal_open = true;
                }
            }
            HomeTopTab::Library | HomeTopTab::Online | HomeTopTab::Settings => {
                if self.free_games_modal_open {
                    self.pending
                        .retain(|c| !matches!(c, CouchCommand::OpenFreeGames));
                    self.pending.push(CouchCommand::CloseFreeGames);
                    self.free_games_modal_open = false;
                }
                self.home.tab = match target {
                    HomeTopTab::Library => HomeTab::Library,
                    HomeTopTab::Online => HomeTab::Multiplayer,
                    HomeTopTab::Settings => HomeTab::Settings,
                    HomeTopTab::FreeGames => unreachable!(),
                };
            }
        }
        self.sync_home_scope();
    }

    fn cycle_home_top_tab(&mut self, forward: bool) {
        let next = match self.current_home_top_tab() {
            Some(cur) => {
                let at = HomeTopTab::CYCLE
                    .iter()
                    .position(|&t| t == cur)
                    .unwrap_or(0);
                let step = if forward {
                    1
                } else {
                    HomeTopTab::CYCLE.len() - 1
                };
                HomeTopTab::CYCLE[(at + step) % HomeTopTab::CYCLE.len()]
            }
            None => {
                if forward {
                    HomeTopTab::Library
                } else {
                    HomeTopTab::Settings
                }
            }
        };
        self.switch_home_top_tab(next);
    }

    fn is_home_library_on_shelf(&self) -> bool {
        self.focus.active_zone().is_none()
            && self.context().memory(|m| m.focused()).is_none()
            && !self.visible_games.is_empty()
    }

    fn selected_shelf_card_center_x(&self) -> Option<f32> {
        if self.visible_games.is_empty() || !self.last_home_screen_rect.is_positive() {
            return None;
        }
        let screen = self.last_home_screen_rect;
        let compact = screen.width() < HOME_COMPACT_WIDTH_PT;
        let pad_x = if compact { 22.0 } else { 32.0 };
        let cols = self.home.grid_columns();
        let col = self.home.selected % cols;
        if col == 0 {
            // Leftmost card aligns with the leading filter pill ("All").
            return Some(screen.left() + pad_x);
        }
        let content_w = (screen.width() - pad_x * 2.0).max(160.0);
        Some(screen.left() + pad_x + (col as f32 + 0.5) * (content_w / cols as f32))
    }

    fn sync_graph_focus_to_egui(&mut self) {
        self.saved_focus_anchor = self.focus.active_control();
        self.focus_nav_sync_pending = true;
        if self.focus.trap_guard().is_editing() {
            if let Some(edit_id) = self.focus.trap_guard().editing_id() {
                self.pending_egui_focus = Some(PendingEguiFocus::Request(edit_id));
            }
            return;
        }
        if self.focus.input_mode() == FocusInputMode::Pointer {
            self.pending_egui_focus = Some(PendingEguiFocus::Surrender);
            return;
        }
        if let Some((_, ctrl, _)) = self.focus.active_control_info() {
            if ctrl.is_text_edit {
                self.pending_egui_focus = Some(PendingEguiFocus::Surrender);
            } else {
                self.pending_egui_focus = Some(PendingEguiFocus::Request(ctrl.id));
            }
        }
    }

    fn sync_egui_memory_focus_into_graph(&mut self, allowed_zones: Option<&[FocusZoneId]>) {
        if self.pending_egui_focus.is_some() {
            return;
        }
        let Some(egui_fid) = self.context().memory(|m| m.focused()) else {
            return;
        };
        if self.focus.active_control() == Some(egui_fid) {
            return;
        }
        let found = self.focus.zones().iter().find_map(|z| {
            if allowed_zones.is_some_and(|allowed| !allowed.contains(&z.id())) {
                return None;
            }
            z.enabled_controls()
                .find(|c| c.id == egui_fid)
                .map(|c| (z.id(), c))
        });
        if let Some((zid, ctrl)) = found {
            let _ = self.focus.set_active(zid, ctrl.id);
            if ctrl.is_text_edit {
                self.focus.trap_guard_mut().enter_editing(ctrl.id);
            }
            self.saved_focus_anchor = Some(ctrl.id);
        }
    }

    fn enter_focus_zone(
        &mut self,
        zone_id: FocusZoneId,
        preferred_x: Option<f32>,
        from_above: bool,
    ) -> bool {
        if self.focus.enter_zone(zone_id, preferred_x, from_above).is_some() {
            self.sync_graph_focus_to_egui();
            true
        } else {
            false
        }
    }

    fn active_control_is_slider(&self) -> bool {
        if self
            .focus
            .active_control_info()
            .is_some_and(|(_, ctrl, _)| ctrl.is_slider())
        {
            return true;
        }
        let ctx = self.context();
        let Some(focused) = ctx.memory(|m| m.focused()) else {
            return false;
        };
        if self.focused_widget_kind == Some((focused, FocusControlKind::Slider)) {
            return true;
        }
        if self.quick_drawer_open && self.drawer.volume_slider == Some(focused) {
            return true;
        }
        if self.view == View::Home
            && self.home.tab == HomeTab::Settings
            && self.home.volume_slider == Some(focused)
        {
            return true;
        }
        ctx.viewport(|vp| {
            vp.prev_pass.widgets.info(focused).is_some_and(|info| {
                matches!(
                    info.typ,
                    egui::WidgetType::Slider | egui::WidgetType::DragValue
                )
            })
        })
    }

    fn record_focus_gained_kind(&mut self, full_output: &egui::FullOutput) {
        let focused = self.context().memory(|m| m.focused());
        if let Some(fid) = focused {
            for event in &full_output.platform_output.events {
                let info = match event {
                    egui::output::OutputEvent::FocusGained(info)
                    | egui::output::OutputEvent::Clicked(info)
                    | egui::output::OutputEvent::ValueChanged(info) => Some(info),
                    _ => None,
                };
                if let Some(info) = info {
                    let kind = match info.typ {
                        egui::WidgetType::TextEdit => FocusControlKind::TextEdit,
                        egui::WidgetType::Slider | egui::WidgetType::DragValue => {
                            FocusControlKind::Slider
                        }
                        egui::WidgetType::SelectableLabel => FocusControlKind::Choice,
                        _ => FocusControlKind::Interactive,
                    };
                    self.focused_widget_kind = Some((fid, kind));
                }
            }
            if self
                .focused_widget_kind
                .is_some_and(|(cached_id, _)| cached_id != fid)
            {
                self.focused_widget_kind = None;
            }
        } else {
            self.focused_widget_kind = None;
        }
    }

    /// Route a directional command through [`FocusGraph`] as the single source
    /// of truth:
    /// - Focused sliders adjust in place on `Left`/`Right` (`ArrowLeft`/`ArrowRight`).
    /// - Focused segmented choices (`form_segmented`) step horizontally across
    ///   siblings on `Left`/`Right` and immediately select the new choice.
    /// - All other widgets traverse spatially via [`FocusGraph::navigate`].
    fn apply_focus_graph_direction(
        &mut self,
        dir: FocusDirection,
        preferred_entry_zone: Option<FocusZoneId>,
    ) -> bool {
        self.sync_egui_memory_focus_into_graph(None);
        if self.focus.trap_guard().is_editing() || self.context().text_edit_focused() {
            // While typing in a TextEdit, directional arrows stay inside the field.
            if matches!(dir, FocusDirection::Left | FocusDirection::Right) {
                let key = if dir == FocusDirection::Right {
                    egui::Key::ArrowRight
                } else {
                    egui::Key::ArrowLeft
                };
                self.push_key(key, egui::Modifiers::NONE);
            }
            return true;
        }

        // 1. Sliders adjust value in place on Left/Right without moving focus away.
        if matches!(dir, FocusDirection::Left | FocusDirection::Right)
            && self.active_control_is_slider()
        {
            self.sync_graph_focus_to_egui();
            let key = if dir == FocusDirection::Right {
                egui::Key::ArrowRight
            } else {
                egui::Key::ArrowLeft
            };
            self.push_key(key, egui::Modifiers::NONE);
            return true;
        }

        // 2. If no control is active yet, enter the preferred body zone first
        //    (so opening Settings/Online/Free Games lands in the body, not Top Bar).
        if self.focus.active_control().is_none() {
            if let Some(entry_zone) = preferred_entry_zone {
                if self.enter_focus_zone(entry_zone, None, true) {
                    return true;
                }
            }
            if self.focus.ensure_valid_focus().is_some() {
                self.sync_graph_focus_to_egui();
                return true;
            }
            return false;
        }

        // 3. Segmented choice controls step horizontally across their option
        //    pills on Left/Right and select the newly focused option cleanly.
        if matches!(dir, FocusDirection::Left | FocusDirection::Right)
            && self
                .focus
                .active_control_info()
                .is_some_and(|(_, ctrl, _)| ctrl.is_choice())
        {
            if let Some(next_id) = self
                .focus
                .step_horizontal_choice(dir == FocusDirection::Right)
            {
                self.focused_widget_kind = Some((next_id, FocusControlKind::Choice));
                self.sync_graph_focus_to_egui();
                self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                self.pending_activation = true;
                return true;
            }
        }

        // 4. Spatial FocusGraph traversal across controls & zones.
        if self.focus.navigate(dir).is_some() {
            self.sync_graph_focus_to_egui();
            true
        } else {
            false
        }
    }

    /// Activate the currently focused control inside `FocusGraph`, respecting
    /// [`FocusTrapGuard`] for `TextEdit` widgets and optional modal zone bounds.
    ///
    /// When `require_prior_focus` is `true` and no valid control is focused yet,
    /// establishes visible focus in `preferred_entry_zone` (or the first allowed
    /// zone) without clicking anything so an unfocused `A` press never blindly
    /// triggers the first top-bar tab.
    fn activate_focused_control(
        &mut self,
        allowed_zones: Option<&[FocusZoneId]>,
        preferred_entry_zone: Option<FocusZoneId>,
        require_prior_focus: bool,
    ) -> bool {
        self.sync_egui_memory_focus_into_graph(allowed_zones);
        if self.focus.trap_guard().is_editing() || self.context().text_edit_focused() {
            // Confirming while typing submits/blurs text cleanly rather than
            // injecting a stray Space into another widget.
            if self.focus.trap_guard().is_editing() {
                let _ = self.focus.back();
                self.context().memory_mut(|m| {
                    if let Some(id) = m.focused() {
                        m.surrender_focus(id);
                    }
                });
            }
            return true;
        }

        let current_zone_allowed = self.focus.active_zone().is_some_and(|zid| {
            allowed_zones.is_none_or(|allowed| allowed.contains(&zid))
        });
        let has_valid_focus = current_zone_allowed
            && self.focus.active_control_info().is_some();

        if !has_valid_focus {
            let entry_zone = preferred_entry_zone
                .or_else(|| allowed_zones.and_then(|z| z.first().copied()));
            if require_prior_focus {
                if let Some(zid) = entry_zone {
                    if !self.enter_focus_zone(zid, None, true)
                        && allowed_zones.is_none()
                        && self.focus.ensure_valid_focus().is_some()
                    {
                        self.sync_graph_focus_to_egui();
                    }
                } else if self.focus.ensure_valid_focus().is_some() {
                    self.sync_graph_focus_to_egui();
                }
                return true;
            }
            if let Some(zid) = entry_zone {
                let _ = self.enter_focus_zone(zid, None, true);
            }
        }

        match self.focus.activate() {
            FocusActivation::None => false,
            FocusActivation::EnteredTextEdit(_) => {
                self.sync_graph_focus_to_egui();
                true
            }
            FocusActivation::ActivateControl(id) => {
                if let Some(allowed) = allowed_zones {
                    if !self
                        .focus
                        .active_zone()
                        .is_some_and(|zid| allowed.contains(&zid))
                    {
                        return false;
                    }
                }
                self.pending_egui_focus = Some(PendingEguiFocus::Request(id));
                self.saved_focus_anchor = Some(id);
                self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                self.pending_activation = true;
                true
            }
        }
    }

    fn capture_popup_opener(&mut self) {
        if self.popup_opener.is_some() {
            return;
        }
        let active = self.focus.active_zone().zip(self.focus.active_control());
        // Hit-test the current frame's pointer position against the already-
        // harvested zones so a same-frame PointerMoved + click (with no prior
        // hover frame) still resolves the exact clicked opener control.
        let (pointer_pos, pointer_clicked) = self.context().input(|i| {
            (
                i.pointer.latest_pos(),
                i.pointer.any_pressed() || i.pointer.any_released(),
            )
        });
        let pointer_hit = pointer_pos.and_then(|pos| {
            self.focus.zones().iter().find_map(|z| {
                if z.id() == FocusZoneId::POPUP_MENU {
                    return None;
                }
                z.enabled_controls()
                    .find(|c| z.control_rect(c.id).is_some_and(|r| r.contains(pos)))
                    .map(|c| (z.id(), c.id))
            })
        });
        let hovered = pointer_hit.or_else(|| self.focus.hovered_target());
        let opened_by_pointer =
            self.focus.input_mode() == FocusInputMode::Pointer || pointer_clicked;
        let candidate = if opened_by_pointer {
            hovered.or(active)
        } else {
            active.or(hovered)
        };
        self.popup_opener = candidate.filter(|&(z, _)| z != FocusZoneId::POPUP_MENU);
    }

    fn drain_deferred_nav_events(&mut self) -> bool {
        if self.deferred_nav_events.is_empty()
            || self.pending_activation
            || self.pending_focus_handoff
        {
            return false;
        }
        let mut drained_any = false;
        while !self.pending_activation && !self.pending_focus_handoff {
            let Some((origin_layer, event, from_gamepad)) = self.deferred_nav_events.pop_front()
            else {
                break;
            };
            // Drop stale deferred events if the prior activation changed the
            // active input layer (for example closing Leave Room confirm or
            // dismissing a popup), so an event meant for the closed layer can
            // never leak into the newly revealed layer underneath.
            if self.active_input_layer() != origin_layer {
                continue;
            }
            let _ = self.handle_nav_internal(event, from_gamepad);
            drained_any = true;
        }
        if drained_any {
            self.context().request_repaint();
        }
        drained_any
    }

    fn restore_pointer_anchor_for_directional(
        &mut self,
        hovered_before: Option<(FocusZoneId, egui::Id)>,
    ) -> bool {
        // 1. If the pointer hovered a concrete enabled control, land directly
        //    on that hovered item via deferred focus so egui fires
        //    `OutputEvent::FocusGained` in both debug and release builds.
        if let Some((hz, hc)) = hovered_before {
            if self.focus.set_active(hz, hc) {
                let kind_unknown = self
                    .focus
                    .active_control_info()
                    .is_some_and(|(_, c, _)| {
                        !c.is_text_edit && !c.is_slider() && !c.is_choice()
                    })
                    && self
                        .focused_widget_kind
                        .is_none_or(|(fid, _)| fid != hc);
                self.sync_graph_focus_to_egui();
                if kind_unknown {
                    self.pending_focus_handoff = true;
                }
                return true;
            }
        }
        // 2. Otherwise restore the remembered focus anchor into FocusGraph + egui
        //    so the directional step continues right from where the user left off
        //    instead of jumping back to the top bar.
        let anchor = self
            .saved_focus_anchor
            .or_else(|| self.focus.active_control());
        if let Some(id) = anchor {
            let found_zone = self
                .focus
                .zones()
                .iter()
                .find(|z| z.enabled_controls().any(|c| c.id == id))
                .map(|z| z.id());
            if let Some(zid) = found_zone {
                if self.focus.set_active(zid, id) {
                    self.sync_graph_focus_to_egui();
                }
            }
        }
        false
    }

    fn handle_nav_internal(&mut self, event: GamepadNavEvent, from_gamepad: bool) -> bool {
        let layer = self.active_input_layer();
        if matches!(
            layer,
            ActiveInputLayer::GameplayPassthrough | ActiveInputLayer::ProfilePicker
        ) {
            return false;
        }

        // Never let a batched follow-up event overwrite `pending_egui_focus` or
        // bypass deferred widget-kind discovery before the queued frame renders.
        if self.pending_activation || self.pending_focus_handoff {
            self.deferred_nav_events
                .push_back((layer, event, from_gamepad));
            return true;
        }

        let was_pointer = self.focus.input_mode() == FocusInputMode::Pointer;
        let hovered_before = self.focus.hovered_target();
        self.focus.set_directional_mode();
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

        // First-chance TextEdit blur on Back across all layers: unwind typing
        // cleanly without ejecting or closing the enclosing screen/modal.
        if event == GamepadNavEvent::Back
            && self.focus.trap_guard().is_editing()
            && matches!(self.focus.back(), FocusBackOutcome::BlurredTextEdit(_))
        {
            self.context().memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
            return true;
        }

        match layer {
            ActiveInputLayer::GameplayPassthrough | ActiveInputLayer::ProfilePicker => false,

            ActiveInputLayer::QuickDrawer => {
                let zone = quick_subview_zone_id(self.drawer.quick_subview);
                match event {
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(FocusDirection::Up, Some(zone));
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(FocusDirection::Down, Some(zone));
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(FocusDirection::Left, Some(zone));
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(FocusDirection::Right, Some(zone));
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(Some(&[zone]), Some(zone), false);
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
                true
            }

            ActiveInputLayer::DockedDrawer => {
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => {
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
                        self.release_focus();
                        self.drawer.tab = TABS[(at + step) % TABS.len()];
                    }
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(FocusDirection::Up, None);
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(FocusDirection::Down, None);
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(FocusDirection::Left, None);
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(FocusDirection::Right, None);
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(None, None, false);
                    }
                    GamepadNavEvent::Back => {
                        if self.wants_keyboard_input() {
                            self.release_focus();
                        } else {
                            self.set_drawer_open(false);
                        }
                    }
                    GamepadNavEvent::ToggleOverlay | GamepadNavEvent::Options => return false,
                }
                true
            }

            ActiveInputLayer::RoomLeaveConfirm => {
                match event {
                    GamepadNavEvent::PrevTab
                    | GamepadNavEvent::NextTab
                    | GamepadNavEvent::Options
                    | GamepadNavEvent::ToggleOverlay => return true,
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::ROOM_LEAVE_CONFIRM),
                        );
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::ROOM_LEAVE_CONFIRM),
                        );
                    }
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::ROOM_LEAVE_CONFIRM),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::ROOM_LEAVE_CONFIRM),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::ROOM_LEAVE_CONFIRM]),
                            Some(FocusZoneId::ROOM_LEAVE_CONFIRM),
                            true,
                        );
                    }
                    GamepadNavEvent::Back => {
                        self.room_leave_confirm_open = false;
                        self.release_focus();
                        self.sync_home_scope();
                    }
                }
                true
            }

            ActiveInputLayer::FreeGamesModal => {
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                    GamepadNavEvent::Options => return false,
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::FREE_GAMES_MODAL),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::FREE_GAMES_MODAL),
                        );
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::FREE_GAMES_MODAL),
                        );
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::FREE_GAMES_MODAL),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::FREE_GAMES_MODAL]),
                            Some(FocusZoneId::FREE_GAMES_MODAL),
                            false,
                        );
                    }
                    GamepadNavEvent::Back | GamepadNavEvent::ToggleOverlay => {
                        self.release_focus();
                        self.free_games_modal_open = false;
                        self.pending.push(CouchCommand::CloseFreeGames);
                    }
                }
                true
            }

            ActiveInputLayer::JoinModal => {
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                    GamepadNavEvent::Options => return false,
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::JOIN_MODAL),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::JOIN_MODAL),
                        );
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::JOIN_MODAL),
                        );
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::JOIN_MODAL),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::JOIN_MODAL]),
                            Some(FocusZoneId::JOIN_MODAL),
                            false,
                        );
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
                true
            }

            ActiveInputLayer::HomeLaunch => {
                let focused = self.context().memory(|m| m.focused()).is_some()
                    || self.focus.active_control().is_some();
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => true,
                    GamepadNavEvent::Activate if !focused => true,
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::HOME_LAUNCH]),
                            Some(FocusZoneId::HOME_LAUNCH),
                            true,
                        );
                        true
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::HOME_LAUNCH),
                        );
                        true
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::HOME_LAUNCH),
                        );
                        true
                    }
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::HOME_LAUNCH),
                        );
                        true
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::HOME_LAUNCH),
                        );
                        true
                    }
                    GamepadNavEvent::Back => {
                        self.pending.push(CouchCommand::CancelLaunch);
                        true
                    }
                    GamepadNavEvent::ToggleOverlay | GamepadNavEvent::Options => false,
                }
            }

            ActiveInputLayer::Ftue => {
                match event {
                    GamepadNavEvent::Options => return false,
                    GamepadNavEvent::PrevTab => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Prev,
                            Some(FocusZoneId::FTUE_STEP_1),
                        );
                    }
                    GamepadNavEvent::NextTab => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Next,
                            Some(FocusZoneId::FTUE_STEP_1),
                        );
                    }
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::FTUE_STEP_1),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::FTUE_STEP_1),
                        );
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::FTUE_STEP_1),
                        );
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::FTUE_STEP_1),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::FTUE_STEP_1]),
                            Some(FocusZoneId::FTUE_STEP_1),
                            false,
                        );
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
                true
            }

            ActiveInputLayer::ModPreview => {
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::MOD_PREVIEW),
                        );
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::MOD_PREVIEW),
                        );
                    }
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::MOD_PREVIEW),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::MOD_PREVIEW),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::MOD_PREVIEW]),
                            Some(FocusZoneId::MOD_PREVIEW),
                            false,
                        );
                    }
                    GamepadNavEvent::Back => {
                        self.release_focus();
                        self.pending.push(CouchCommand::DismissModProfilePreview);
                    }
                    GamepadNavEvent::ToggleOverlay | GamepadNavEvent::Options => return false,
                }
                true
            }

            ActiveInputLayer::GameSettings => {
                // Exclusive modal ownership (Opus P0-3): consume every directional,
                // tab, options, and activate event inside `HOME_GAME_SETTINGS` so
                // inputs can never reach the hidden Library shelf behind this panel.
                match event {
                    GamepadNavEvent::PrevTab
                    | GamepadNavEvent::NextTab
                    | GamepadNavEvent::Options => return true,
                    GamepadNavEvent::ToggleOverlay => return false,
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::HOME_GAME_SETTINGS),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::HOME_GAME_SETTINGS),
                        );
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::HOME_GAME_SETTINGS),
                        );
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::HOME_GAME_SETTINGS),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::HOME_GAME_SETTINGS]),
                            Some(FocusZoneId::HOME_GAME_SETTINGS),
                            true,
                        );
                    }
                    GamepadNavEvent::Back => {
                        if self.wants_keyboard_input() {
                            self.release_focus();
                        } else {
                            self.release_focus();
                            self.pending.push(CouchCommand::CloseGameSettings);
                        }
                    }
                }
                true
            }

            ActiveInputLayer::ControlsInspector => {
                if self.home.controls_capture.is_some()
                    || self.home.controls_state.awaiting_physical_button()
                {
                    if event == GamepadNavEvent::Back {
                        if self.home.controls_capture.take().is_some() {
                            self.pending.push(CouchCommand::CancelButtonRemap);
                        } else {
                            self.home.controls_state.screen =
                                crate::controls::OnePadScreen::Main;
                        }
                        self.release_focus();
                        return true;
                    }
                    return true;
                }

                match event {
                    GamepadNavEvent::PrevTab
                    | GamepadNavEvent::NextTab
                    | GamepadNavEvent::ToggleOverlay
                    | GamepadNavEvent::Options => return true,
                    GamepadNavEvent::Up => {
                        if !self
                            .home
                            .controls_state
                            .step_target_grid_focus(self.context(), 0, -1)
                        {
                            self.apply_focus_graph_direction(
                                FocusDirection::Up,
                                Some(FocusZoneId::CONTROLLERS),
                            );
                        }
                    }
                    GamepadNavEvent::Down => {
                        if !self
                            .home
                            .controls_state
                            .step_target_grid_focus(self.context(), 0, 1)
                        {
                            self.apply_focus_graph_direction(
                                FocusDirection::Down,
                                Some(FocusZoneId::CONTROLLERS),
                            );
                        }
                    }
                    GamepadNavEvent::Left => {
                        if !self
                            .home
                            .controls_state
                            .step_target_grid_focus(self.context(), -1, 0)
                        {
                            self.apply_focus_graph_direction(
                                FocusDirection::Left,
                                Some(FocusZoneId::CONTROLLERS),
                            );
                        }
                    }
                    GamepadNavEvent::Right => {
                        if !self
                            .home
                            .controls_state
                            .step_target_grid_focus(self.context(), 1, 0)
                        {
                            self.apply_focus_graph_direction(
                                FocusDirection::Right,
                                Some(FocusZoneId::CONTROLLERS),
                            );
                        }
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::CONTROLLERS]),
                            Some(FocusZoneId::CONTROLLERS),
                            true,
                        );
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
                }
                true
            }

            ActiveInputLayer::BuildQueue => {
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::HOME_BUILD_QUEUE),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::HOME_BUILD_QUEUE),
                        );
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::HOME_BUILD_QUEUE),
                        );
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::HOME_BUILD_QUEUE),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::HOME_BUILD_QUEUE]),
                            Some(FocusZoneId::HOME_BUILD_QUEUE),
                            true,
                        );
                    }
                    GamepadNavEvent::Back => {
                        self.home.build_queue_open = false;
                        self.release_focus();
                        self.sync_home_scope();
                    }
                    GamepadNavEvent::ToggleOverlay | GamepadNavEvent::Options => return false,
                }
                true
            }

            ActiveInputLayer::GameOptionsPopover => {
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::HOME_OPTIONS),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::HOME_OPTIONS),
                        );
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::HOME_OPTIONS),
                        );
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::HOME_OPTIONS),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::HOME_OPTIONS]),
                            Some(FocusZoneId::HOME_OPTIONS),
                            true,
                        );
                    }
                    GamepadNavEvent::Back => {
                        if self.wants_keyboard_input() {
                            self.release_focus();
                        } else {
                            self.home.options_open = false;
                            self.release_focus();
                            self.sync_home_scope();
                        }
                    }
                    GamepadNavEvent::Options => {
                        if !self.wants_keyboard_input() {
                            self.home.options_open = false;
                            self.release_focus();
                            self.sync_home_scope();
                            return true;
                        }
                        return false;
                    }
                    GamepadNavEvent::ToggleOverlay => return false,
                }
                true
            }

            ActiveInputLayer::PopupMenu => {
                match event {
                    GamepadNavEvent::PrevTab
                    | GamepadNavEvent::NextTab
                    | GamepadNavEvent::Left
                    | GamepadNavEvent::Right
                    | GamepadNavEvent::Options => return true,
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::POPUP_MENU),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::POPUP_MENU),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            Some(&[FocusZoneId::POPUP_MENU]),
                            Some(FocusZoneId::POPUP_MENU),
                            true,
                        );
                    }
                    GamepadNavEvent::Back | GamepadNavEvent::ToggleOverlay => {
                        egui::Popup::close_all(self.context());
                        self.focus.clear_active();
                        self.focused_widget_kind = None;
                        if let Some((_, opener_id)) = self.popup_opener {
                            self.pending_egui_focus = Some(PendingEguiFocus::Request(opener_id));
                            self.saved_focus_anchor = Some(opener_id);
                            self.focus_nav_sync_pending = true;
                        } else {
                            self.pending_egui_focus = Some(PendingEguiFocus::Surrender);
                        }
                        self.context().request_repaint();
                    }
                }
                true
            }

            ActiveInputLayer::HomeLibrary => {
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => {
                        self.cycle_home_top_tab(event == GamepadNavEvent::NextTab);
                    }
                    GamepadNavEvent::Up => {
                        let cols = self.home.grid_columns();
                        if self.is_home_library_on_shelf() {
                            if let Some(next_idx) = self.home.selected.checked_sub(cols) {
                                self.home.selected = next_idx;
                                let id = self.visible_games[next_idx].0.clone();
                                self.home.preferred_id = Some(id.clone());
                                self.home.active_id = Some(id);
                                self.home.reveal_selected = true;
                            } else {
                                let card_x = self.selected_shelf_card_center_x();
                                if !self.enter_focus_zone(
                                    FocusZoneId::HOME_FILTER_ROW,
                                    card_x,
                                    false,
                                ) {
                                    let _ = self.enter_focus_zone(
                                        FocusZoneId::HOME_TOP_BAR,
                                        card_x,
                                        false,
                                    );
                                }
                            }
                        } else if self.focus.active_zone()
                            == Some(FocusZoneId::HOME_LAUNCH_DOCK)
                            && !self.visible_games.is_empty()
                        {
                            self.release_focus();
                        } else {
                            self.apply_focus_graph_direction(
                                FocusDirection::Up,
                                Some(FocusZoneId::HOME_FILTER_ROW),
                            );
                        }
                    }
                    GamepadNavEvent::Down => {
                        let count = self.visible_games.len();
                        let cols = self.home.grid_columns();
                        if self.is_home_library_on_shelf() {
                            let target = if self.home.selected + cols < count {
                                Some(self.home.selected + cols)
                            } else if self.home.selected / cols < (count - 1) / cols {
                                Some(count - 1)
                            } else {
                                None
                            };
                            if let Some(next_idx) = target {
                                self.home.selected = next_idx;
                                let id = self.visible_games[next_idx].0.clone();
                                self.home.preferred_id = Some(id.clone());
                                self.home.active_id = Some(id);
                                self.home.reveal_selected = true;
                            } else {
                                let card_x = self.selected_shelf_card_center_x();
                                let _ = self.enter_focus_zone(
                                    FocusZoneId::HOME_LAUNCH_DOCK,
                                    card_x,
                                    true,
                                );
                            }
                        } else if self.focus.active_zone()
                            == Some(FocusZoneId::HOME_FILTER_ROW)
                            && !self.visible_games.is_empty()
                        {
                            self.release_focus();
                        } else {
                            self.apply_focus_graph_direction(
                                FocusDirection::Down,
                                Some(FocusZoneId::HOME_FILTER_ROW),
                            );
                        }
                    }
                    GamepadNavEvent::Left | GamepadNavEvent::Right => {
                        let right = event == GamepadNavEvent::Right;
                        if self.is_home_library_on_shelf() {
                            let count = self.visible_games.len();
                            let step = if right { 1 } else { count - 1 };
                            self.home.selected = (self.home.selected + step) % count;
                            let id = self.visible_games[self.home.selected].0.clone();
                            self.home.preferred_id = Some(id.clone());
                            self.home.active_id = Some(id);
                            self.home.reveal_selected = true;
                        } else {
                            let dir = if right {
                                FocusDirection::Right
                            } else {
                                FocusDirection::Left
                            };
                            self.apply_focus_graph_direction(
                                dir,
                                Some(FocusZoneId::HOME_TOP_BAR),
                            );
                        }
                    }
                    GamepadNavEvent::Activate => {
                        if self.is_home_library_on_shelf() {
                            if let Some((id, available)) =
                                self.visible_games.get(self.home.selected)
                            {
                                if *available {
                                    self.pending
                                        .push(CouchCommand::Play { id: id.clone() });
                                }
                            }
                        } else {
                            self.activate_focused_control(
                                None,
                                Some(FocusZoneId::HOME_LIBRARY),
                                true,
                            );
                        }
                    }
                    GamepadNavEvent::Back => {
                        if self.wants_keyboard_input()
                            || self.focus.active_zone().is_some()
                            || self.context().memory(|m| m.focused()).is_some()
                        {
                            self.release_focus();
                        } else if self.home.has_active_filter() {
                            self.home.clear_filter();
                        } else {
                            return false;
                        }
                    }
                    GamepadNavEvent::Options => {
                        if !self.wants_keyboard_input() && !self.visible_games.is_empty() {
                            self.home.options_open = true;
                            self.release_focus();
                            self.focus_nav_sync_pending = true;
                            self.sync_home_scope();
                            return true;
                        }
                        return false;
                    }
                    GamepadNavEvent::ToggleOverlay => return false,
                }
                true
            }

            ActiveInputLayer::HomeFreeGamesTab => {
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => {
                        self.cycle_home_top_tab(event == GamepadNavEvent::NextTab);
                    }
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::FREE_GAMES_MODAL),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::FREE_GAMES_MODAL),
                        );
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::FREE_GAMES_MODAL),
                        );
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::FREE_GAMES_MODAL),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            None,
                            Some(FocusZoneId::FREE_GAMES_MODAL),
                            true,
                        );
                    }
                    GamepadNavEvent::Back => {
                        if self.wants_keyboard_input() {
                            self.release_focus();
                        } else if self.focus.active_zone() == Some(FocusZoneId::HOME_TOP_BAR) {
                            if !self.enter_focus_zone(
                                FocusZoneId::FREE_GAMES_MODAL,
                                None,
                                true,
                            ) {
                                self.switch_home_top_tab(HomeTopTab::Library);
                            }
                        } else {
                            self.switch_home_top_tab(HomeTopTab::Library);
                        }
                    }
                    GamepadNavEvent::ToggleOverlay | GamepadNavEvent::Options => return false,
                }
                true
            }

            ActiveInputLayer::HomeRoomLobby => {
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => {
                        // Preserve Staging quick-chat on gamepad bumpers while
                        // ignoring keyboard PageUp/PageDown or typing state.
                        if from_gamepad && !self.wants_keyboard_input() {
                            if event == GamepadNavEvent::NextTab {
                                self.home.pending_send_quick_chat = true;
                            } else {
                                self.home.pending_cycle_quick_chat = true;
                            }
                            return true;
                        }
                        return false;
                    }
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Up,
                            Some(FocusZoneId::HOME_ROOM),
                        );
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Down,
                            Some(FocusZoneId::HOME_ROOM),
                        );
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Left,
                            Some(FocusZoneId::HOME_ROOM),
                        );
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(
                            FocusDirection::Right,
                            Some(FocusZoneId::HOME_ROOM),
                        );
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(
                            None,
                            Some(FocusZoneId::HOME_ROOM),
                            true,
                        );
                    }
                    GamepadNavEvent::Back => {
                        if self.wants_keyboard_input() {
                            self.release_focus();
                        } else if self.home.staging.peer_options_member.is_some() {
                            self.home.staging.peer_options_member = None;
                        } else if self.focus.active_zone() == Some(FocusZoneId::HOME_TOP_BAR) {
                            if !self.enter_focus_zone(FocusZoneId::HOME_ROOM, None, true) {
                                self.release_focus();
                            }
                        } else {
                            // Never silently tab-hop to Library while seated in an
                            // active room: open the Leave Room confirmation modal.
                            self.room_leave_confirm_open = true;
                            self.release_focus();
                            self.focus_nav_sync_pending = true;
                            self.sync_home_scope();
                        }
                    }
                    GamepadNavEvent::Options => {
                        if !self.wants_keyboard_input() {
                            self.home.pending_toggle_peer_options = true;
                            return true;
                        }
                        return false;
                    }
                    GamepadNavEvent::ToggleOverlay => return false,
                }
                true
            }

            ActiveInputLayer::HomeMultiplayerBrowser
            | ActiveInputLayer::HomeSettings
            | ActiveInputLayer::HomeAddRom => {
                let body_zone = match layer {
                    ActiveInputLayer::HomeMultiplayerBrowser => FocusZoneId::HOME_MULTIPLAYER,
                    ActiveInputLayer::HomeSettings => FocusZoneId::HOME_SETTINGS,
                    ActiveInputLayer::HomeAddRom => FocusZoneId::HOME_ADD_ROM,
                    _ => unreachable!(),
                };
                match event {
                    GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => {
                        self.cycle_home_top_tab(event == GamepadNavEvent::NextTab);
                    }
                    GamepadNavEvent::Up => {
                        self.apply_focus_graph_direction(FocusDirection::Up, Some(body_zone));
                    }
                    GamepadNavEvent::Down => {
                        self.apply_focus_graph_direction(FocusDirection::Down, Some(body_zone));
                    }
                    GamepadNavEvent::Left => {
                        self.apply_focus_graph_direction(FocusDirection::Left, Some(body_zone));
                    }
                    GamepadNavEvent::Right => {
                        self.apply_focus_graph_direction(FocusDirection::Right, Some(body_zone));
                    }
                    GamepadNavEvent::Activate => {
                        self.activate_focused_control(None, Some(body_zone), true);
                    }
                    GamepadNavEvent::Back => {
                        if self.wants_keyboard_input() {
                            self.release_focus();
                        } else if layer == ActiveInputLayer::HomeMultiplayerBrowser
                            && self.home.create_room_open
                        {
                            self.home.create_room_open = false;
                            self.release_focus();
                        } else if self.focus.active_zone() == Some(FocusZoneId::HOME_TOP_BAR) {
                            if !self.enter_focus_zone(body_zone, None, true) {
                                self.switch_home_top_tab(HomeTopTab::Library);
                            }
                        } else {
                            self.switch_home_top_tab(HomeTopTab::Library);
                        }
                    }
                    GamepadNavEvent::ToggleOverlay | GamepadNavEvent::Options => return false,
                }
                true
            }
        }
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
                    let active_layer = self.active_input_layer();
                    let online_shortcuts_ok = matches!(
                        active_layer,
                        ActiveInputLayer::HomeMultiplayerBrowser
                            | ActiveInputLayer::HomeRoomLobby
                    );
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
                    let library_shortcuts_ok = active_layer == ActiveInputLayer::HomeLibrary;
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
                    let focused = self.context().memory(|memory| memory.focused()).is_some()
                        || self.focus.active_zone().is_some();
                    let nav = match key.logical_key {
                        Key::Named(NamedKey::ArrowUp) => Some(GamepadNavEvent::Up),
                        Key::Named(NamedKey::ArrowDown) => Some(GamepadNavEvent::Down),
                        Key::Named(NamedKey::ArrowLeft) => Some(GamepadNavEvent::Left),
                        Key::Named(NamedKey::ArrowRight) => Some(GamepadNavEvent::Right),
                        Key::Named(NamedKey::Enter) => Some(GamepadNavEvent::Activate),
                        Key::Named(NamedKey::PageUp) => Some(GamepadNavEvent::PrevTab),
                        Key::Named(NamedKey::PageDown) => Some(GamepadNavEvent::NextTab),
                        Key::Named(NamedKey::Escape)
                            if active_layer != ActiveInputLayer::HomeLibrary
                                || focused
                                || self.home.has_active_filter() =>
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
    /// one or more [`FocusZone`]s inside [`FocusGraph`], track pointer hover
    /// anchors, and enforce strict modal focus trapping so focus can never
    /// escape an active modal or Quick Drawer.
    fn sync_live_focus_graph_zones(
        &mut self,
        specs: &[ZoneHarvestSpec],
        strict_modal: bool,
        keep_unfocused_when_idle: bool,
    ) {
        let ctx = self.context().clone();
        self.focus.begin_frame();
        let mut claimed_ids: Vec<egui::Id> = Vec::new();
        let mut hovered: Option<(FocusZoneId, egui::Id)> = None;
        let mut any_controls = false;
        let mut first_non_empty_zone: Option<FocusZoneId> = None;

        for &spec in specs {
            let (zone, zone_hovered) = harvest_focus_zone_from_pass(
                &ctx,
                spec,
                self.focused_widget_kind,
                &mut claimed_ids,
            );
            if zone.has_enabled_controls() {
                any_controls = true;
                if first_non_empty_zone.is_none() {
                    first_non_empty_zone = Some(zone.id());
                }
            }
            if let Some(hid) = zone_hovered {
                hovered = Some((zone.id(), hid));
            }
            self.focus.register_zone(zone);
        }

        if self.focus.input_mode() == FocusInputMode::Pointer {
            if let Some((hz, hid)) = hovered {
                self.focus.on_pointer_hover(hz, hid);
                self.saved_focus_anchor = Some(hid);
            }
            if !self.wants_keyboard_input() {
                self.focus.sync_egui_focus(&ctx);
            }
            self.focus_nav_sync_pending = false;
            return;
        }

        let focused = ctx.memory(|m| m.focused());
        let focused_match = focused.and_then(|fid| {
            self.focus.zones().iter().find_map(|z| {
                z.enabled_controls()
                    .find(|c| c.id == fid)
                    .map(|c| (z.id(), c))
            })
        });

        if strict_modal {
            if let Some((zid, ctrl)) = focused_match {
                let _ = self.focus.set_active(zid, ctrl.id);
                if ctrl.is_text_edit {
                    self.focus.trap_guard_mut().enter_editing(ctrl.id);
                }
                self.saved_focus_anchor = Some(ctrl.id);
            } else if self
                .focus
                .active_control_info()
                .is_some_and(|(_, c, _)| c.is_text_edit && !self.focus.trap_guard().is_editing())
                && focused.is_none()
            {
                // Intentionally highlighting a TextEdit without trapping focus.
            } else if any_controls
                && (focused.is_some()
                    || self.focus_nav_sync_pending
                    || specs.iter().any(|s| {
                        matches!(
                            s.zone_id,
                            FocusZoneId::HOME_BUILD_QUEUE
                                | FocusZoneId::HOME_GAME_SETTINGS
                                | FocusZoneId::ROOM_LEAVE_CONFIRM
                                | FocusZoneId::POPUP_MENU
                        )
                    }))
            {
                // Clamp escaped focus or initialize missing modal focus
                // deterministically inside the active modal zone.
                let _ = self.focus.ensure_valid_focus();
                self.focus.sync_egui_focus(&ctx);
                self.saved_focus_anchor = self.focus.active_control();
                ctx.request_repaint();
            } else if !any_controls && focused.is_some() {
                // Empty/stubbed modal still traps focus: never let underlying
                // Home controls keep focus behind it.
                ctx.memory_mut(|m| {
                    if let Some(fid) = m.focused() {
                        m.surrender_focus(fid);
                    }
                });
            }
        } else if let Some((zid, ctrl)) = focused_match {
            let _ = self.focus.set_active(zid, ctrl.id);
            if ctrl.is_text_edit {
                self.focus.trap_guard_mut().enter_editing(ctrl.id);
            }
            self.saved_focus_anchor = Some(ctrl.id);
        } else if self.focus.active_control_info().is_some() {
            // FocusGraph owns an active control (e.g. a highlighted TextEdit
            // not yet in editing mode, or a newly navigated widget whose egui
            // focus is being synced).
            self.focus.sync_egui_focus(&ctx);
            self.saved_focus_anchor = self.focus.active_control();
        } else if !keep_unfocused_when_idle && self.focus_nav_sync_pending && any_controls {
            if let Some(zid) = first_non_empty_zone {
                let _ = self.focus.enter_zone(zid, None, true);
                self.focus.sync_egui_focus(&ctx);
                self.saved_focus_anchor = self.focus.active_control();
            }
        } else if keep_unfocused_when_idle && focused.is_none() {
            // Shelf owns selection on Home Library when no bar/dock control is active.
            self.focus.clear_active();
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
            self.popup_opener = None;
            self.deferred_nav_events.clear();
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
        if !self.in_room_lobby
            || self.home.tab != HomeTab::Multiplayer
            || self.launching
            || self.ftue_active
        {
            self.room_leave_confirm_open = false;
        }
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
        self.last_home_screen_rect = screen_rect;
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
        let mut room_leave_layer = None;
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
        let controls_was_open = home.controls_open;
        let build_queue_allowed = snapshot.launch.is_none()
            && !snapshot.ftue.as_ref().is_some_and(|ftue| ftue.visible)
            && !snapshot.join_modal_open
            && !snapshot.homebrew.is_some_and(|hb| hb.open)
            && snapshot.mod_profile_preview.is_none()
            && snapshot.game_settings.is_none()
            && self.profile.is_none();
        let build_queue_drawn = build_queue_was_open && build_queue_allowed;
        let profile = &mut self.profile;
        let room_leave_confirm_open = &mut self.room_leave_confirm_open;
        let pending_egui_focus = self.pending_egui_focus.take();
        self.pending_activation = false;
        self.pending_focus_handoff = false;
        let full_output = ctx.run_ui(raw, |ui| {
            if let Some(req) = pending_egui_focus {
                apply_pending_egui_focus(ui.ctx(), req);
            }
            home.focus.mirror_visual_focus_from(focus);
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
            } else if *room_leave_confirm_open && snapshot.room.is_some() {
                ui.add_enabled_ui(false, |ui| draw_base(ui, &mut commands));
                room_leave_layer = Some(draw_room_leave_confirm_modal(
                    ui,
                    room_leave_confirm_open,
                    &mut commands,
                ));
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
                if (!build_queue_was_open && home.build_queue_open && build_queue_allowed)
                    || (!controls_was_open && home.controls_open && build_queue_allowed)
                {
                    // Overlay just opened during this frame's click/activation;
                    // immediately schedule its first render pass.
                    ui.ctx().request_repaint();
                }
                let _ = focus.apply_scroll_into_view(ui, SCROLL_INTO_VIEW_MARGIN_PT);
            }
            if profile.is_none() {
                paint_highlighted_text_edit_ring(ui, focus, Some(&home.focus));
            }
        });
        self.record_focus_gained_kind(&full_output);
        let build_queue_just_opened =
            !build_queue_was_open && self.home.build_queue_open && build_queue_allowed;
        let controls_just_opened =
            !controls_was_open && self.home.controls_open && build_queue_allowed;
        if build_queue_just_opened || controls_just_opened {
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
        self.last_room_leave_layer = room_leave_layer;
        if open_picker || close_picker || self.profile.is_some() {
            if open_picker || close_picker {
                self.popup_opener = None;
                self.deferred_nav_events.clear();
                self.release_focus();
                self.profile = open_picker.then(Default::default);
                ctx.request_repaint();
            }
            return finish(full_output, commands);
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

        let mut extra_repaint = false;
        let popup_open = egui::Popup::is_any_open(&ctx);
        if popup_open {
            self.capture_popup_opener();
        }
        if !build_queue_just_opened && !controls_just_opened {
            let compact = screen_rect.width() < HOME_COMPACT_WIDTH_PT;
            let top_bar_h = if compact {
                HOME_TOP_BAR_COMPACT_PT
            } else {
                HOME_TOP_BAR_PT
            };
            let filter_h = if compact {
                HOME_FILTER_ROW_COMPACT_PT
            } else {
                HOME_FILTER_ROW_DESKTOP_PT
            };
            let dock_h = if compact {
                HOME_DOCK_COMPACT_PT
            } else {
                HOME_DOCK_DESKTOP_PT
            };
            let top_bar_rect = Rect::from_min_max(
                screen_rect.min,
                Pos2::new(screen_rect.right(), screen_rect.top() + top_bar_h),
            );
            let filter_rect = Rect::from_min_max(
                Pos2::new(screen_rect.left(), screen_rect.top() + top_bar_h),
                Pos2::new(
                    screen_rect.right(),
                    screen_rect.top() + top_bar_h + filter_h + 2.0,
                ),
            );
            let dock_rect = Rect::from_min_max(
                Pos2::new(
                    screen_rect.left(),
                    (screen_rect.bottom() - dock_h).max(filter_rect.bottom()),
                ),
                screen_rect.max,
            );

            let top_bar_spec = ZoneHarvestSpec {
                zone_id: FocusZoneId::HOME_TOP_BAR,
                layout: ZoneLayout::HorizontalRow,
                boundary: ZoneBoundary::ContainedPrimaryClampCross,
                bounds: HarvestBounds::VisibleBand(top_bar_rect),
                layer: LayerFilter::NonForeground,
            };

            match self.active_input_layer() {
                ActiveInputLayer::RoomLeaveConfirm => {
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::ROOM_LEAVE_CONFIRM,
                            layout: ZoneLayout::HorizontalRow,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::Any,
                            layer: room_leave_layer
                                .map_or(LayerFilter::Any, LayerFilter::Exact),
                        }],
                        true,
                        false,
                    );
                }
                ActiveInputLayer::FreeGamesModal => {
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::FREE_GAMES_MODAL,
                            layout: ZoneLayout::Spatial2D,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::Any,
                            layer: free_games_layer
                                .map_or(LayerFilter::Any, LayerFilter::Exact),
                        }],
                        free_games_layer.is_some(),
                        false,
                    );
                }
                ActiveInputLayer::JoinModal => {
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::JOIN_MODAL,
                            layout: ZoneLayout::Spatial2D,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::Any,
                            layer: join_modal_layer
                                .map_or(LayerFilter::Any, LayerFilter::Exact),
                        }],
                        true,
                        false,
                    );
                }
                ActiveInputLayer::ModPreview => {
                    let body_rect = Rect::from_min_max(
                        Pos2::new(screen_rect.left(), screen_rect.top() + HOME_TOP_BAR_PT),
                        Pos2::new(
                            screen_rect.right(),
                            (screen_rect.bottom() - HOME_COUCH_BAR_PT)
                                .max(screen_rect.top() + HOME_TOP_BAR_PT),
                        ),
                    );
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::MOD_PREVIEW,
                            layout: ZoneLayout::HorizontalRow,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::Rect(body_rect),
                            layer: LayerFilter::NonForeground,
                        }],
                        true,
                        false,
                    );
                }
                ActiveInputLayer::GameSettings => {
                    // Exclude the Home Top Bar so Game Settings traps focus
                    // strictly within its own scrollable body panel (Opus P0-3).
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::HOME_GAME_SETTINGS,
                            layout: ZoneLayout::Spatial2D,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::ExcludeVisibleBand(top_bar_rect),
                            layer: LayerFilter::NonForeground,
                        }],
                        true,
                        false,
                    );
                }
                ActiveInputLayer::HomeLaunch => {
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::HOME_LAUNCH,
                            layout: ZoneLayout::HorizontalRow,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::ExcludeVisibleBand(top_bar_rect),
                            layer: LayerFilter::NonForeground,
                        }],
                        false,
                        false,
                    );
                }
                ActiveInputLayer::ControlsInspector => {
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::CONTROLLERS,
                            layout: ZoneLayout::Spatial2D,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::Any,
                            layer: LayerFilter::Any,
                        }],
                        true,
                        false,
                    );
                }
                ActiveInputLayer::BuildQueue if build_queue_drawn => {
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::HOME_BUILD_QUEUE,
                            layout: ZoneLayout::Spatial2D,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::ExcludeVisibleBand(top_bar_rect),
                            layer: LayerFilter::NonForeground,
                        }],
                        true,
                        false,
                    );
                }
                ActiveInputLayer::GameOptionsPopover => {
                    let popover_layer = egui::LayerId::new(
                        egui::Order::Foreground,
                        egui::Id::new(GAME_OPTIONS_POPOVER_LAYER_SALT),
                    );
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::HOME_OPTIONS,
                            layout: ZoneLayout::Spatial2D,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::Any,
                            layer: LayerFilter::Exact(popover_layer),
                        }],
                        true,
                        false,
                    );
                }
                ActiveInputLayer::PopupMenu => {
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::POPUP_MENU,
                            layout: ZoneLayout::VerticalList,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::Any,
                            layer: LayerFilter::OpenPopup,
                        }],
                        true,
                        false,
                    );
                }
                ActiveInputLayer::Ftue => {
                    self.sync_live_focus_graph_zones(
                        &[ZoneHarvestSpec {
                            zone_id: FocusZoneId::FTUE_STEP_1,
                            layout: ZoneLayout::Spatial2D,
                            boundary: ZoneBoundary::CrossZoneWrap,
                            bounds: HarvestBounds::Any,
                            layer: LayerFilter::Any,
                        }],
                        false,
                        false,
                    );
                }
                ActiveInputLayer::HomeLibrary => {
                    let mut specs = vec![
                        top_bar_spec,
                        ZoneHarvestSpec {
                            zone_id: FocusZoneId::HOME_FILTER_ROW,
                            layout: ZoneLayout::HorizontalRow,
                            boundary: ZoneBoundary::ContainedPrimaryClampCross,
                            bounds: HarvestBounds::VisibleBand(filter_rect),
                            layer: LayerFilter::NonForeground,
                        },
                    ];
                    if self.visible_games.is_empty() {
                        specs.push(ZoneHarvestSpec {
                            zone_id: FocusZoneId::HOME_LIBRARY,
                            layout: ZoneLayout::Spatial2D,
                            boundary: ZoneBoundary::ContainedPrimaryClampCross,
                            bounds: HarvestBounds::Any,
                            layer: LayerFilter::NonForeground,
                        });
                    } else {
                        specs.push(ZoneHarvestSpec {
                            zone_id: FocusZoneId::HOME_LAUNCH_DOCK,
                            layout: ZoneLayout::HorizontalRow,
                            boundary: ZoneBoundary::ContainedPrimaryClampCross,
                            bounds: HarvestBounds::VisibleBand(dock_rect),
                            layer: LayerFilter::NonForeground,
                        });
                    }
                    self.sync_live_focus_graph_zones(
                        &specs,
                        false,
                        !self.visible_games.is_empty(),
                    );
                }
                ActiveInputLayer::HomeFreeGamesTab => {
                    self.sync_live_focus_graph_zones(
                        &[
                            top_bar_spec,
                            ZoneHarvestSpec {
                                zone_id: FocusZoneId::FREE_GAMES_MODAL,
                                layout: ZoneLayout::Spatial2D,
                                boundary: ZoneBoundary::ContainedPrimaryClampCross,
                                bounds: HarvestBounds::ExcludeVisibleBand(top_bar_rect),
                                layer: LayerFilter::NonForeground,
                            },
                        ],
                        false,
                        false,
                    );
                }
                ActiveInputLayer::HomeRoomLobby => {
                    self.sync_live_focus_graph_zones(
                        &[
                            top_bar_spec,
                            ZoneHarvestSpec {
                                zone_id: FocusZoneId::HOME_ROOM,
                                layout: ZoneLayout::Spatial2D,
                                boundary: ZoneBoundary::ContainedPrimaryClampCross,
                                bounds: HarvestBounds::ExcludeVisibleBand(top_bar_rect),
                                layer: LayerFilter::NonForeground,
                            },
                        ],
                        false,
                        false,
                    );
                }
                ActiveInputLayer::HomeMultiplayerBrowser => {
                    self.sync_live_focus_graph_zones(
                        &[
                            top_bar_spec,
                            ZoneHarvestSpec {
                                zone_id: FocusZoneId::HOME_MULTIPLAYER,
                                layout: ZoneLayout::Spatial2D,
                                boundary: ZoneBoundary::ContainedPrimaryClampCross,
                                bounds: HarvestBounds::ExcludeVisibleBand(top_bar_rect),
                                layer: LayerFilter::NonForeground,
                            },
                        ],
                        false,
                        false,
                    );
                }
                ActiveInputLayer::HomeSettings => {
                    self.sync_live_focus_graph_zones(
                        &[
                            top_bar_spec,
                            ZoneHarvestSpec {
                                zone_id: FocusZoneId::HOME_SETTINGS,
                                layout: ZoneLayout::Spatial2D,
                                boundary: ZoneBoundary::ContainedPrimaryClampCross,
                                bounds: HarvestBounds::ExcludeVisibleBand(top_bar_rect),
                                layer: LayerFilter::NonForeground,
                            },
                        ],
                        false,
                        false,
                    );
                }
                ActiveInputLayer::HomeAddRom
                | ActiveInputLayer::BuildQueue
                | ActiveInputLayer::GameplayPassthrough
                | ActiveInputLayer::QuickDrawer
                | ActiveInputLayer::DockedDrawer
                | ActiveInputLayer::ProfilePicker => {
                    self.sync_live_focus_graph_zones(
                        &[
                            top_bar_spec,
                            ZoneHarvestSpec {
                                zone_id: FocusZoneId::HOME_ADD_ROM,
                                layout: ZoneLayout::Spatial2D,
                                boundary: ZoneBoundary::ContainedPrimaryClampCross,
                                bounds: HarvestBounds::ExcludeVisibleBand(top_bar_rect),
                                layer: LayerFilter::NonForeground,
                            },
                        ],
                        false,
                        false,
                    );
                }
            }
            if !popup_open {
                if let Some((opener_zone, opener_id)) = self.popup_opener.take() {
                    if self.focus.active_control() != Some(opener_id)
                        && self.focus.set_active(opener_zone, opener_id)
                    {
                        self.sync_graph_focus_to_egui();
                        extra_repaint = true;
                    }
                }
            }
            extra_repaint |= self.drain_deferred_nav_events();
        }
        let mut frame = finish(full_output, commands);
        frame.needs_immediate_repaint |= extra_repaint;
        frame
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
            self.popup_opener = None;
            self.deferred_nav_events.clear();
            self.release_focus();
            self.home.options_open = false;
            self.ftue_active = false;
            self.join_modal_open = false;
            self.free_games_modal_open = false;
            self.room_leave_confirm_open = false;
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
        let pending_egui_focus = self.pending_egui_focus.take();
        self.pending_activation = false;
        self.pending_focus_handoff = false;
        let full_output = ctx.run_ui(raw, |ui| {
            if let Some(req) = pending_egui_focus {
                apply_pending_egui_focus(ui.ctx(), req);
            }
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
                paint_highlighted_text_edit_ring(ui, focus, None);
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
        self.record_focus_gained_kind(&full_output);
        if close_quick_chat {
            self.quick_chat_open = false;
            self.last_quick_chat_rect = None;
            self.release_focus();
        } else {
            self.last_quick_chat_rect = quick_chat_open.then_some(quick_chat_rect).flatten();
        }
        self.last_docked_rect = None;
        self.last_quick_rect = quick_open.then_some(rail_rect);

        let mut extra_repaint = false;
        if quick_open {
            let popup_open = egui::Popup::is_any_open(&ctx);
            if popup_open {
                self.capture_popup_opener();
            }
            if popup_open {
                self.sync_live_focus_graph_zones(
                    &[ZoneHarvestSpec {
                        zone_id: FocusZoneId::POPUP_MENU,
                        layout: ZoneLayout::VerticalList,
                        boundary: ZoneBoundary::CrossZoneWrap,
                        bounds: HarvestBounds::Any,
                        layer: LayerFilter::OpenPopup,
                    }],
                    true,
                    false,
                );
            } else {
                let zone_id = quick_subview_zone_id(self.drawer.quick_subview);
                // Keep vertically scrolled offscreen controls inside the Quick
                // Drawer's horizontal column registered in the focus zone so D-pad
                // Down can traverse into expanded disclosures and scroll them into
                // view instead of clamping back to the header, while Spatial2D
                // preserves Left/Right stepping on segmented controls & sliders.
                self.sync_live_focus_graph_zones(
                    &[ZoneHarvestSpec {
                        zone_id,
                        layout: ZoneLayout::Spatial2D,
                        boundary: ZoneBoundary::CrossZoneWrap,
                        bounds: HarvestBounds::HorizontalSpan {
                            left: rail_rect.left(),
                            right: rail_rect.right(),
                        },
                        layer: LayerFilter::Any,
                    }],
                    true,
                    false,
                );
                if self.drawer.confirm_leave_match && self.drawer.focus_stay_next_frame {
                    if let Some(stay_id) = self.drawer.stay_button_id {
                        if self.focus.set_active(zone_id, stay_id) {
                            self.saved_focus_anchor = Some(stay_id);
                        }
                    }
                }
                if let Some((opener_zone, opener_id)) = self.popup_opener.take() {
                    if self.focus.active_control() != Some(opener_id)
                        && self.focus.set_active(opener_zone, opener_id)
                    {
                        self.sync_graph_focus_to_egui();
                        extra_repaint = true;
                    }
                }
            }
            extra_repaint |= self.drain_deferred_nav_events();
        } else {
            self.popup_opener = None;
            self.deferred_nav_events.clear();
            self.focus.begin_frame();
        }

        if close_quick {
            self.set_quick_drawer_open(false);
        }
        if ptt != self.ptt_held {
            self.ptt_held = ptt;
            commands.push(CouchCommand::SetPushToTalk(ptt));
        }
        let mut frame = finish(full_output, commands);
        frame.needs_immediate_repaint |= extra_repaint;
        frame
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
        set_ctx_ui_scale_mode(self.context(), self.scale_mode);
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
enum LayerFilter {
    Any,
    Exact(egui::LayerId),
    NonForeground,
    /// Matches only layers belonging to an open `egui::Popup` menu/dropdown
    /// (verified via `egui::Popup::is_id_open` outside `ctx.viewport(...)`).
    OpenPopup,
}

impl LayerFilter {
    fn matches_in_viewport(self, layer_id: egui::LayerId) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(required) => layer_id == required,
            Self::NonForeground => layer_id.order < egui::Order::Foreground,
            Self::OpenPopup => layer_id.order >= egui::Order::Foreground,
        }
    }
}

#[derive(Clone, Copy)]
enum HarvestBounds {
    Any,
    Rect(Rect),
    /// Matches non-scrolling chrome bands (Top Bar, Filter Row, Launch Dock)
    /// using both `rect` and `interact_rect` so scrolled-out-of-view body
    /// widgets inside a ScrollArea can never leak into a fixed header/footer bar.
    VisibleBand(Rect),
    /// Matches any widget outside a fixed visible band (including scrolled
    /// offscreen ScrollArea items whose `interact_rect` is empty).
    ExcludeVisibleBand(Rect),
    /// Confines harvesting to a modal/drawer column horizontally while keeping
    /// vertically scrolled offscreen controls eligible for focus traversal.
    HorizontalSpan { left: f32, right: f32 },
}

impl HarvestBounds {
    fn matches(self, rect: Rect, interact_rect: Rect) -> bool {
        match self {
            Self::Any => true,
            Self::Rect(limit) => limit.contains(rect.center()),
            Self::VisibleBand(band) => {
                interact_rect.is_positive()
                    && band.contains(rect.center())
                    && band.contains(interact_rect.center())
            }
            Self::ExcludeVisibleBand(band) => {
                !(interact_rect.is_positive()
                    && band.contains(rect.center())
                    && band.contains(interact_rect.center()))
            }
            Self::HorizontalSpan { left, right } => {
                let cx = rect.center().x;
                cx >= left && cx <= right
            }
        }
    }
}

#[derive(Clone, Copy)]
struct ZoneHarvestSpec {
    zone_id: FocusZoneId,
    layout: ZoneLayout,
    boundary: ZoneBoundary,
    bounds: HarvestBounds,
    layer: LayerFilter,
}

struct RawHarvestCandidate {
    layer_id: egui::LayerId,
    order: egui::Order,
    y: i32,
    x: i32,
    id: egui::Id,
    rect: Rect,
    interact_rect: Rect,
    senses_drag: bool,
    info_typ: Option<egui::WidgetType>,
}

struct HarvestCandidate {
    order: egui::Order,
    y: i32,
    x: i32,
    id: egui::Id,
    rect: Rect,
    interact_rect: Rect,
    kind: FocusControlKind,
}

fn harvest_focus_zone_from_pass(
    ctx: &egui::Context,
    spec: ZoneHarvestSpec,
    focused_widget_kind: Option<(egui::Id, FocusControlKind)>,
    claimed_ids: &mut Vec<egui::Id>,
) -> (FocusZone, Option<egui::Id>) {
    let mut zone = FocusZone::new(spec.zone_id)
        .with_layout(spec.layout)
        .with_boundary(spec.boundary);
    let mut hovered_id = None;
    let pointer_pos = ctx.input(|i| i.pointer.latest_pos());
    let mut raw_candidates: Vec<RawHarvestCandidate> = Vec::new();

    ctx.viewport(|vp| {
        for (&layer_id, widgets) in vp.prev_pass.widgets.layers() {
            if !spec.layer.matches_in_viewport(layer_id) {
                continue;
            }
            for w in widgets {
                if !w.enabled || !w.sense.is_focusable() || !w.rect.is_positive() {
                    continue;
                }
                if claimed_ids.contains(&w.id) {
                    continue;
                }
                if !spec.bounds.matches(w.rect, w.interact_rect) {
                    continue;
                }
                let info_typ = vp.prev_pass.widgets.info(w.id).map(|info| info.typ);
                raw_candidates.push(RawHarvestCandidate {
                    layer_id,
                    order: layer_id.order,
                    y: (w.rect.min.y * 10.0).round() as i32,
                    x: (w.rect.min.x * 10.0).round() as i32,
                    id: w.id,
                    rect: w.rect,
                    interact_rect: w.interact_rect,
                    senses_drag: w.sense.senses_drag(),
                    info_typ,
                });
            }
        }
    });

    // Resolve open-popup layer ownership and TextEdit state outside
    // `ctx.viewport(...)` to avoid re-entering egui's internal context lock.
    let mut candidates: Vec<HarvestCandidate> = raw_candidates
        .into_iter()
        .filter(|raw| {
            !matches!(spec.layer, LayerFilter::OpenPopup)
                || egui::Popup::is_id_open(ctx, raw.layer_id.id)
        })
        .map(|raw| {
            let kind = if egui::TextEdit::load_state(ctx, raw.id).is_some() {
                FocusControlKind::TextEdit
            } else if let Some((_, known_kind)) =
                focused_widget_kind.filter(|&(fid, _)| fid == raw.id)
            {
                known_kind
            } else if let Some(typ) = raw.info_typ {
                match typ {
                    egui::WidgetType::TextEdit => FocusControlKind::TextEdit,
                    egui::WidgetType::Slider | egui::WidgetType::DragValue => {
                        FocusControlKind::Slider
                    }
                    egui::WidgetType::SelectableLabel => FocusControlKind::Choice,
                    _ => FocusControlKind::Interactive,
                }
            } else if raw.senses_drag
                && !matches!(
                    spec.zone_id,
                    FocusZoneId::HOME_ROOM | FocusZoneId::QUICK_ROOM
                )
            {
                FocusControlKind::Slider
            } else {
                FocusControlKind::Interactive
            };
            HarvestCandidate {
                order: raw.order,
                y: raw.y,
                x: raw.x,
                id: raw.id,
                rect: raw.rect,
                interact_rect: raw.interact_rect,
                kind,
            }
        })
        .collect();

    // Deterministic ordering independent of HashMap layer iteration order:
    // horizontal bars sort left-to-right; vertical/2D zones sort top-to-bottom.
    if spec.layout == ZoneLayout::HorizontalRow {
        candidates.sort_by_key(|c| (c.order, c.x, c.y));
    } else {
        candidates.sort_by_key(|c| (c.order, c.y, c.x));
    }

    for cand in candidates {
        if claimed_ids.contains(&cand.id) {
            continue;
        }
        claimed_ids.push(cand.id);
        match cand.kind {
            FocusControlKind::TextEdit => zone.register_text_edit_with_rect(cand.id, true, cand.rect),
            FocusControlKind::Slider => zone.register_slider_with_rect(cand.id, true, cand.rect),
            FocusControlKind::Choice => zone.register_choice_with_rect(cand.id, true, cand.rect),
            FocusControlKind::Interactive => zone.register_enabled_with_rect(cand.id, true, cand.rect),
        }
        if let Some(pos) = pointer_pos {
            if cand.interact_rect.contains(pos) {
                hovered_id = Some(cand.id);
            }
        }
    }

    (zone, hovered_id)
}

/// Foreground confirmation modal shown when `B`/`Esc` is pressed inside an
/// active Online Room Lobby so the player is never silently tab-hopped to
/// Library while remaining seated.
fn draw_room_leave_confirm_modal(
    ui: &mut egui::Ui,
    open: &mut bool,
    commands: &mut Vec<CouchCommand>,
) -> egui::LayerId {
    let screen = ui.ctx().content_rect();
    let area_id = egui::Id::new(ROOM_LEAVE_CONFIRM_LAYER_SALT);
    let layer_id = egui::LayerId::new(egui::Order::Foreground, area_id);
    let card_w = (screen.width() - 32.0).clamp(280.0, 420.0);

    egui::Area::new(area_id)
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ui.ctx(), |ui| {
            ui.set_min_size(screen.size());
            ui.set_max_size(screen.size());
            ui.painter().rect_filled(
                screen,
                egui::CornerRadius::ZERO,
                egui::Color32::from_rgba_unmultiplied(6, 7, 10, 200),
            );

            let card_rect = Rect::from_center_size(screen.center(), Vec2::new(card_w, 168.0));
            let mut card_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(card_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            egui::Frame::new()
                .fill(super::theme::HOME_BG)
                .stroke(egui::Stroke::new(1.0, super::theme::HAIRLINE_STRONG))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin::same(22))
                .show(&mut card_ui, |ui| {
                    ui.set_width((card_w - 44.0).max(200.0));
                    ui.spacing_mut().item_spacing.y = 8.0;
                    ui.label(
                        egui::RichText::new("Leave Online Room?")
                            .font(super::theme::display_font(20.0))
                            .color(super::theme::TEXT),
                    );
                    ui.label(
                        egui::RichText::new(
                            "You are currently seated in this room. Leave this online room?",
                        )
                        .font(super::theme::ui_regular(13.0))
                        .color(super::theme::TEXT_SECONDARY),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let stay = super::widgets::form_secondary_button(ui, "Stay in Room");
                        if stay.clicked() {
                            *open = false;
                        }
                        let leave = super::widgets::destructive_button(ui, "Leave Room");
                        if leave.clicked() {
                            *open = false;
                            commands.push(CouchCommand::LeaveRoom);
                        }
                    });
                });
        });

    ui.ctx().memory_mut(|m| m.set_modal_layer(layer_id));
    layer_id
}

fn apply_pending_egui_focus(ctx: &egui::Context, req: PendingEguiFocus) {
    ctx.memory_mut(|m| match req {
        PendingEguiFocus::Request(id) => {
            if m.focused() != Some(id) {
                m.request_focus(id);
            }
        }
        PendingEguiFocus::Surrender => {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        }
    });
}

/// Paint a crisp directional focus ring around a highlighted `TextEdit` that
/// is not currently in text-editing mode and whose parent view did not already
/// render a `form_text_input` focus ring via `HomeState::focus`.
fn paint_highlighted_text_edit_ring(
    ui: &egui::Ui,
    focus: &FocusGraph,
    home_focus: Option<&FocusGraph>,
) {
    if !focus.show_focus_ring() || focus.trap_guard().is_editing() {
        return;
    }
    let Some((_, ctrl, Some(rect))) = focus.active_control_info() else {
        return;
    };
    if !ctrl.is_text_edit || !rect.is_positive() {
        return;
    }
    if home_focus.is_some_and(|hf| {
        hf.zones().iter().any(|z| {
            // Library Top Bar search registers a raw `egui::TextEdit` without a
            // `form_text_input` focus ring, so never exclude `HOME_TOP_BAR`.
            z.id() != FocusZoneId::HOME_TOP_BAR
                && z.controls().iter().any(|c| c.id == ctrl.id)
        })
    }) {
        return;
    }
    let painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new("fn64-text-edit-focus-ring"),
    ));
    painter.rect_stroke(
        rect.expand(2.5),
        egui::CornerRadius::same(8),
        egui::Stroke::new(2.0, super::theme::FOCUS_RING),
        egui::StrokeKind::Outside,
    );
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

        // 4. Home LB/RB switches top-level tabs consistently (Library <-> Free Games <-> Online <-> Settings),
        //    never hijacking Library genre filters, while preserving Staging quick-chat.
        let mut room_snap = sample_home(InputGlyphSet::StandardAbxy);
        room_snap.room = Some(RoomInfo {
            code: "ROOM42",
            ..RoomInfo::default()
        });
        step_home(&mut ui, &room_snap);
        // On Library, RB switches to Free Games (does NOT hijack Library genre filter).
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert!(ui.free_games_modal_open());
        assert_eq!(ui.home.filter, crate::couch::home::LibraryFilter::All);
        // Another RB advances Free Games -> Online; emits CloseFreeGames cleanly.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert!(!ui.free_games_modal_open());
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
        step_home(&mut ui, &room_snap);

        // In an active room lobby, RB sends Quick Chat instead of switching tabs away.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
        assert_eq!(
            step_home(&mut ui, &room_snap).commands,
            [CouchCommand::SendChat("Ready!".into())]
        );

        // Outside a room (Online Lobby browser), RB switches Online -> Settings -> Library,
        // and Back from Settings returns to Library.
        let lobby_snap = sample_home(InputGlyphSet::StandardAbxy);
        step_home(&mut ui, &lobby_snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(ui.home_tab(), HomeTab::Settings);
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
            ui.release_focus();
            step_home(&mut ui, &snap);
            assert_eq!(ui.active_glyph_set(), pad_set);

            // Navigate Shelf -> Filter Row -> Top Bar and step Right onto a deeper top-bar item.
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
            step_home(&mut ui, &snap);
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
            step_home(&mut ui, &snap);
            let first_id = ui
                .focus_graph()
                .zones()
                .iter()
                .find(|z| z.id() == FocusZoneId::HOME_TOP_BAR)
                .and_then(|z| z.enabled_controls().next())
                .map(|c| c.id);
            let mut anchor_id = None;
            for _ in 0..6 {
                assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
                step_home(&mut ui, &snap);
                let cur = ui.context().memory(|m| m.focused());
                if cur.is_some() && cur != first_id && !ui.wants_keyboard_input() {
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
            // continues from the remembered anchor rather than snapping to top bar's first item.
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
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

    #[test]
    fn fn64_1529_top_bar_filter_row_and_shelf_navigation_zero_ejection_nso_pad() {
        use crate::couch::model::{
            BuildQueueUi, HomebrewCatalogState, HomebrewShelfUi,
        };
        use crate::couch::profile_picker::{Accent, BuiltInAvatar, ProfileAvatar, UserProfile};

        let profiles = [UserProfile {
            id: "default".into(),
            name: "Player 1".into(),
            avatar: ProfileAvatar::BuiltIn {
                icon: BuiltInAvatar::ControllerPort,
            },
            accent: Accent::Cyan,
            created_at_epoch_s: 1,
        }];
        let active_builds = [crate::couch::model::BuildQueueActiveItem {
            id: "alpenglow",
            title: "Alpenglow GP",
            stage: crate::couch::model::BuildQueueStage::Compiling,
            progress_percent: 42,
            elapsed: std::time::Duration::from_secs(5),
            foreground: false,
            compiler_jobs: 2,
        }];
        let snap = CouchHomeSnapshot {
            profiles: &profiles,
            active_player: Some("default"),
            homebrew: Some(HomebrewShelfUi {
                open: false,
                catalog: HomebrewCatalogState::Idle,
                entries: &[],
                busy_id: None,
                notice: None,
            }),
            build_queue: Some(BuildQueueUi {
                active: &active_builds,
                waiting: &[],
                concurrency: crate::couch::model::BuildConcurrency::Auto,
                ..BuildQueueUi::default()
            }),
            ..sample_home(InputGlyphSet::ClassicSixButton)
        };

        let mut ui = CouchUi::new();
        let initial_frame = step_home(&mut ui, &snap);
        assert_eq!(ui.selected_game_id(), Some("alpenglow"));
        assert!(ui.is_home_library_on_shelf());

        // 1. Shelf row 0 + Up -> Filter Row (NOT bottom Launch Dock!).
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_FILTER_ROW),
            "Up from shelf row 0 must land cleanly in Filter Row"
        );
        let filter_count = ui
            .focus_graph()
            .zones()
            .iter()
            .find(|z| z.id() == FocusZoneId::HOME_FILTER_ROW)
            .map_or(0, |z| z.enabled_controls().count());
        assert!(
            filter_count >= 5,
            "Filter Row should include All, Favorites, genres, Build Queue, Sort; got {filter_count}"
        );

        // Left/Right steps horizontally across EVERY Filter Row control with ZERO shelf ejection!
        let mut filter_visited = std::collections::HashSet::new();
        for _ in 0..filter_count {
            if let Some(id) = ui.context().memory(|m| m.focused()) {
                filter_visited.insert(id);
            }
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
            let _ = step_home(&mut ui, &snap);
            assert_eq!(
                ui.focus_graph().active_zone(),
                Some(FocusZoneId::HOME_FILTER_ROW),
                "Right in Filter Row must never eject focus to the Library shelf"
            );
            assert_eq!(
                ui.selected_game_id(),
                Some("alpenglow"),
                "Right in Filter Row must never mutate shelf selection"
            );
        }
        assert_eq!(
            filter_visited.len(),
            filter_count,
            "Right traversal must visit every Filter Row control including Build Queue & Sort"
        );

        // 2. Filter Row + Up -> Top Bar.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_TOP_BAR),
            "Up from Filter Row must transition cleanly into Top Bar"
        );
        // Up again clamps safely in Top Bar (never wraps to bottom Launch Dock).
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_TOP_BAR),
            "Up at Top Bar must stay in Top Bar"
        );

        // Left/Right steps horizontally across ALL Top Bar items
        // (Library, Free Games, Online, Settings, Search, Add ROM, Profile) with ZERO shelf ejection!
        let top_bar_count = ui
            .focus_graph()
            .zones()
            .iter()
            .find(|z| z.id() == FocusZoneId::HOME_TOP_BAR)
            .map_or(0, |z| z.enabled_controls().count());
        assert_eq!(
            top_bar_count, 7,
            "Top Bar must register all 7 items (Library, Free Games, Online, Settings, Search, Add ROM, Profile)"
        );

        let find_text_pos = |frame: &CouchFrame, text: &str| -> Option<Pos2> {
            frame.full_output.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.visual_bounding_rect().center())
                }
                _ => None,
            })
        };
        let expected_top_labels = ["Library", "Free Games", "Online", "Settings", "Add ROM"];
        let mut seen_top_ids = std::collections::HashSet::new();
        let mut seen_top_labels = std::collections::BTreeSet::new();
        for _ in 0..top_bar_count {
            let focused_id = ui
                .context()
                .memory(|m| m.focused())
                .expect("Top Bar must keep an active focused control");
            seen_top_ids.insert(focused_id);
            if let Some(resp) = ui.context().read_response(focused_id) {
                for &lbl in &expected_top_labels {
                    if let Some(pos) = find_text_pos(&initial_frame, lbl) {
                        if resp.rect.expand(4.0).contains(pos) {
                            seen_top_labels.insert(lbl);
                        }
                    }
                }
            }
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
            let _ = step_home(&mut ui, &snap);
            assert_eq!(
                ui.focus_graph().active_zone(),
                Some(FocusZoneId::HOME_TOP_BAR),
                "Right in Top Bar must never eject focus to the shelf"
            );
            assert_eq!(
                ui.selected_game_id(),
                Some("alpenglow"),
                "Right in Top Bar must never mutate shelf selection"
            );
        }
        assert_eq!(
            seen_top_ids.len(),
            top_bar_count,
            "Right traversal must visit every Top Bar item including Search and Profile"
        );
        for &lbl in &expected_top_labels {
            assert!(
                seen_top_labels.contains(lbl),
                "Top Bar Right traversal never visited {lbl:?}"
            );
        }

        // Verify activating Profile chip (rightmost item) via pure D-pad + A opens Profile Picker,
        // and B closes it cleanly back to Home with zero focus traps!
        let profile_id = ui
            .focus_graph()
            .zones()
            .iter()
            .find(|z| z.id() == FocusZoneId::HOME_TOP_BAR)
            .and_then(|z| z.enabled_controls().last())
            .map(|c| c.id)
            .expect("Profile chip is rightmost Top Bar control");
        for _ in 0..top_bar_count {
            if ui.context().memory(|m| m.focused()) == Some(profile_id) {
                break;
            }
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
            let _ = step_home(&mut ui, &snap);
        }
        assert_eq!(ui.context().memory(|m| m.focused()), Some(profile_id));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let _ = step_home(&mut ui, &snap);
        assert!(
            ui.profile.is_some(),
            "Activating Profile chip in Top Bar with A must open Profile Picker"
        );
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_home(&mut ui, &snap);
        assert!(
            ui.profile.is_none(),
            "Pressing B must close Profile Picker cleanly"
        );

        // 3. Top Bar -> Down -> Filter Row -> Down -> Shelf!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut ui, &snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(ui.focus_graph().active_zone(), Some(FocusZoneId::HOME_TOP_BAR));

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_FILTER_ROW),
            "Down from Top Bar must land cleanly in Filter Row"
        );
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        let _ = step_home(&mut ui, &snap);
        assert!(
            ui.is_home_library_on_shelf(),
            "Down from Filter Row must return cleanly to Library Shelf"
        );

        // 4. B from Top Bar or Filter Row returns cleanly to Shelf.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut ui, &snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(ui.focus_graph().active_zone(), Some(FocusZoneId::HOME_TOP_BAR));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_home(&mut ui, &snap);
        assert!(
            ui.is_home_library_on_shelf(),
            "B from Top Bar must return cleanly to Library Shelf"
        );

        // 5. Shelf bottom row + Down -> Launch Dock -> Left/Right (no ejection!) -> Up back to Shelf.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_LAUNCH_DOCK),
            "Down from bottom row of Shelf must enter Launch Dock"
        );
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_LAUNCH_DOCK),
            "Right in Launch Dock must stay in Launch Dock (zero shelf ejection)"
        );
        assert_eq!(ui.selected_game_id(), Some("alpenglow"));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut ui, &snap);
        assert!(
            ui.is_home_library_on_shelf(),
            "Up from Launch Dock must return cleanly to Library Shelf"
        );
    }

    #[test]
    fn fn64_1529_lr_tab_cycle_includes_free_games_and_preserves_staging_and_modals() {
        use crate::couch::model::{HomebrewCatalogState, HomebrewShelfUi};

        let mut ui = CouchUi::new();
        let mut free_games_open = false;
        let run_host_step = |ui: &mut CouchUi, fg_open: &mut bool| -> Vec<CouchCommand> {
            let snap = CouchHomeSnapshot {
                homebrew: Some(HomebrewShelfUi {
                    open: *fg_open,
                    catalog: HomebrewCatalogState::Idle,
                    entries: &[],
                    busy_id: None,
                    notice: None,
                }),
                ..sample_home(InputGlyphSet::ClassicSixButton)
            };
            let mut f = ui.run_home(VP, 1.0, &snap);
            f.full_output.textures_delta.clear();
            for cmd in &f.commands {
                match cmd {
                    CouchCommand::OpenFreeGames => *fg_open = true,
                    CouchCommand::CloseFreeGames => *fg_open = false,
                    _ => {}
                }
            }
            let snap2 = CouchHomeSnapshot {
                homebrew: Some(HomebrewShelfUi {
                    open: *fg_open,
                    catalog: HomebrewCatalogState::Idle,
                    entries: &[],
                    busy_id: None,
                    notice: None,
                }),
                ..sample_home(InputGlyphSet::ClassicSixButton)
            };
            let mut f2 = ui.run_home(VP, 1.0, &snap2);
            f2.full_output.textures_delta.clear();
            f.commands.extend(f2.commands);
            f.commands
        };

        let _ = run_host_step(&mut ui, &mut free_games_open);
        assert_eq!(ui.home_tab(), HomeTab::Library);
        assert!(!free_games_open);

        // Forward R cycle: Library -> Free Games -> Online -> Settings -> Library.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        let cmds = run_host_step(&mut ui, &mut free_games_open);
        assert_eq!(cmds, [CouchCommand::OpenFreeGames]);
        assert!(free_games_open);
        assert_eq!(
            ui.home.filter,
            crate::couch::home::LibraryFilter::All,
            "R on Library must never hijack Library genre filter"
        );

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        let cmds = run_host_step(&mut ui, &mut free_games_open);
        assert_eq!(cmds, [CouchCommand::CloseFreeGames]);
        assert!(!free_games_open);
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        let cmds = run_host_step(&mut ui, &mut free_games_open);
        assert!(cmds.is_empty());
        assert_eq!(ui.home_tab(), HomeTab::Settings);

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        let cmds = run_host_step(&mut ui, &mut free_games_open);
        assert!(cmds.is_empty());
        assert_eq!(ui.home_tab(), HomeTab::Library);

        // Reverse L cycle: Library -> Settings -> Online -> Free Games -> Library.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        let _ = run_host_step(&mut ui, &mut free_games_open);
        assert_eq!(ui.home_tab(), HomeTab::Settings);

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        let _ = run_host_step(&mut ui, &mut free_games_open);
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        let cmds = run_host_step(&mut ui, &mut free_games_open);
        assert_eq!(cmds, [CouchCommand::OpenFreeGames]);
        assert!(free_games_open);

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        let cmds = run_host_step(&mut ui, &mut free_games_open);
        assert_eq!(cmds, [CouchCommand::CloseFreeGames]);
        assert!(!free_games_open);
        assert_eq!(ui.home_tab(), HomeTab::Library);

        // Active Online Room staging still preserves L/R quick chat (never switches tabs).
        ui.select_home_tab(HomeTab::Multiplayer);
        let mut room_snap = sample_home(InputGlyphSet::ClassicSixButton);
        room_snap.room = Some(RoomInfo {
            code: "NSO64",
            ..RoomInfo::default()
        });
        let _ = step_home(&mut ui, &room_snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        let frame = step_home(&mut ui, &room_snap);
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
        assert_eq!(frame.commands, [CouchCommand::SendChat("One sec".into())]);
    }

    #[test]
    fn fn64_1529_p0_3_game_settings_and_options_block_all_shelf_leaks() {
        use crate::couch::model::{GameSettingsModalState, SaveChipChoice};

        let mut ui = CouchUi::new();
        let base_snap = sample_home(InputGlyphSet::ClassicSixButton);
        let _ = step_home(&mut ui, &base_snap);
        assert_eq!(ui.selected_game_id(), Some("alpenglow"));

        // 1. Per-game Settings panel open: Right + A + L/R + Options NEVER touch
        //    the hidden Library shelf or launch another game!
        let mut gs_snap = base_snap.clone();
        gs_snap.game_settings = Some(GameSettingsModalState {
            game_id: "alpenglow",
            title: "Alpenglow GP",
            raw_title: Some("ALPENGLOW"),
            genre: Some("Racing"),
            custom_title: None,
            custom_genre: None,
            rom_sha256: Some("abc123"),
            save_file_summary: "No save files yet",
            save_chip: SaveChipChoice::Auto,
            detected_save_chip: Some("EEPROM 4K"),
            in_room: false,
            notice: None,
            cheats: None,
            native: NativeStatus::InstantReady,
            engine_unavailable_note: None,
        });
        let _ = step_home(&mut ui, &gs_snap);
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_GAME_SETTINGS)
        );

        let mut leaked_commands = Vec::new();
        for ev in [
            GamepadNavEvent::Right,
            GamepadNavEvent::Activate,
            GamepadNavEvent::Right,
            GamepadNavEvent::NextTab,
            GamepadNavEvent::PrevTab,
            GamepadNavEvent::Options,
            GamepadNavEvent::Down,
            GamepadNavEvent::Left,
            GamepadNavEvent::Activate,
        ] {
            assert!(ui.handle_gamepad_nav(ev));
            let f = step_home(&mut ui, &gs_snap);
            leaked_commands.extend(f.commands);
            assert_eq!(
                ui.selected_game_id(),
                Some("alpenglow"),
                "event {ev:?} while GameSettings is open mutated hidden shelf selection"
            );
            assert_eq!(ui.home_tab(), HomeTab::Library);
            assert!(!ui.free_games_modal_open());
            assert!(!ui.home.options_open);
            assert_eq!(
                ui.focus_graph().active_zone(),
                Some(FocusZoneId::HOME_GAME_SETTINGS)
            );
        }
        assert!(
            !leaked_commands
                .iter()
                .any(|c| matches!(c, CouchCommand::Play { .. } | CouchCommand::ColdBoot { .. })),
            "GameSettings leaked a Play/ColdBoot command to the hidden shelf: {leaked_commands:?}"
        );

        // First Back blurs the TextEdit entered by Activate; second Back closes GameSettings.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let blur_frame = step_home(&mut ui, &gs_snap);
        assert!(blur_frame.commands.is_empty());
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let close_frame = step_home(&mut ui, &gs_snap);
        assert_eq!(close_frame.commands, [CouchCommand::CloseGameSettings]);
        assert_eq!(ui.selected_game_id(), Some("alpenglow"));

        // 2. Options popover open on Library: Right + NextTab + Activate NEVER
        //    mutate shelf selection or launch a different game behind the popover!
        let _ = step_home(&mut ui, &base_snap);
        ui.set_home_options_open(true);
        let _ = step_home(&mut ui, &base_snap);
        for ev in [
            GamepadNavEvent::Right,
            GamepadNavEvent::NextTab,
            GamepadNavEvent::PrevTab,
            GamepadNavEvent::Right,
        ] {
            assert!(ui.handle_gamepad_nav(ev));
            let f = step_home(&mut ui, &base_snap);
            assert_eq!(
                ui.selected_game_id(),
                Some("alpenglow"),
                "event {ev:?} while Options popover is open mutated shelf selection"
            );
            assert!(!ui.free_games_modal_open());
            assert!(
                !f.commands.iter().any(|c| matches!(c, CouchCommand::Play { .. })),
                "Options popover leaked Play: {:?}",
                f.commands
            );
        }
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_home(&mut ui, &base_snap);
        assert!(!ui.home.options_open);
    }

    #[test]
    fn fn64_1529_p1_3_left_right_adjusts_sliders_and_segmented_choices_without_tabbing_away() {
        use crate::couch::model::{
            GameAspect, GameAudio, GameAudioChange, HomeSettingsUi, LatencyPresetChoice,
            LatencyState, PresentModeOption,
        };

        // 1. Settings tab: Left/Right adjusts Aspect Ratio segmented choice and Game Volume slider!
        let mut ui = CouchUi::new();
        ui.select_home_tab(HomeTab::Settings);
        let mut settings_snap = sample_home(InputGlyphSet::StandardAbxy);
        settings_snap.home_settings = Some(HomeSettingsUi {
            aspect: GameAspect::FourThree,
            volume_percent: 80,
            latency_preset: LatencyPresetChoice::Safe,
            ..HomeSettingsUi::default()
        });
        let settings_frame = step_home(&mut ui, &settings_snap);

        // Navigate Down until focused on Interface Scale ("Compact" pill).
        let find_text = |frame: &CouchFrame, text: &str| -> Option<Pos2> {
            frame.full_output.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.visual_bounding_rect().center())
                }
                _ => None,
            })
        };
        let compact_pos = find_text(&settings_frame, UiScaleMode::Compact.label())
            .expect("Compact scale pill visible");
        let mut on_compact = false;
        for _ in 0..10 {
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
            let _ = step_home(&mut ui, &settings_snap);
            if let Some(fid) = ui.context().memory(|m| m.focused()) {
                if ui
                    .context()
                    .read_response(fid)
                    .is_some_and(|r| r.rect.expand(4.0).contains(compact_pos))
                {
                    on_compact = true;
                    break;
                }
            }
        }
        assert!(on_compact, "D-pad Down must reach Interface Scale segmented choice");

        // Stepping Right moves Compact -> Couch -> Tv and immediately emits SetUiScaleMode(Tv),
        // then Left steps Tv -> Couch and emits SetUiScaleMode(Couch)!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right)); // -> Couch (already active)
        let _ = step_home(&mut ui, &settings_snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right)); // -> Tv
        let tv_frame = step_home(&mut ui, &settings_snap);
        assert!(
            tv_frame
                .commands
                .contains(&CouchCommand::SetUiScaleMode(UiScaleMode::Tv)),
            "Right on Interface Scale segmented choice must select Tv, got {:?}; focused_kind={:?}; active_info={:?}; scale={:?}",
            tv_frame.commands,
            ui.focused_widget_kind,
            ui.focus_graph().active_control_info(),
            ui.ui_scale_mode()
        );
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Left)); // -> Couch
        let couch_frame = step_home(&mut ui, &settings_snap);
        assert!(
            couch_frame
                .commands
                .contains(&CouchCommand::SetUiScaleMode(UiScaleMode::Couch)),
            "Left on Interface Scale segmented choice must select Couch, got {:?}",
            couch_frame.commands
        );

        // Navigate Down to Aspect Ratio (4:3 active): Right immediately selects 16:9!
        let four_three_pos = find_text(&couch_frame, "4:3").expect("4:3 pill visible");
        let mut on_aspect = false;
        for _ in 0..10 {
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
            let _ = step_home(&mut ui, &settings_snap);
            if let Some(fid) = ui.context().memory(|m| m.focused()) {
                if ui
                    .context()
                    .read_response(fid)
                    .is_some_and(|r| r.rect.expand(4.0).contains(four_three_pos))
                {
                    on_aspect = true;
                    break;
                }
            }
        }
        assert!(on_aspect, "D-pad Down must reach Aspect Ratio segmented choice");
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let aspect_frame = step_home(&mut ui, &settings_snap);
        assert!(
            aspect_frame
                .commands
                .contains(&CouchCommand::SetAspect(GameAspect::Wide16x9)),
            "Right on Aspect Ratio segmented choice must select 16:9, got {:?}",
            aspect_frame.commands
        );

        // Navigate Down until the Game Volume slider is focused.
        let mut reached_slider = false;
        for _ in 0..18 {
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
            let _ = step_home(&mut ui, &settings_snap);
            if ui.active_control_is_slider() {
                reached_slider = true;
                break;
            }
        }
        assert!(reached_slider, "D-pad Down must reach Settings Game Volume slider");
        let slider_id = ui.context().memory(|m| m.focused()).expect("slider focused");

        // Pressing Right adjusts volume UP while KEEPING focus on the slider (never tabs away!).
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let up_frame = step_home(&mut ui, &settings_snap);
        assert_eq!(
            ui.context().memory(|m| m.focused()),
            Some(slider_id),
            "Right on slider must adjust value in place, never tab away"
        );
        assert!(
            up_frame.commands.iter().any(|c| matches!(
                c,
                CouchCommand::GameAudio(GameAudioChange::Volume { percent: 81, .. })
            )),
            "Right on Game Volume slider at 80% must emit Volume(81), got {:?}",
            up_frame.commands
        );

        // 2. In-Game Quick Drawer Audio subview:
        //    Left/Right adjusts the Game Volume slider in place AND steps the
        //    Audio Latency segmented choice (instead of sending Tab/Shift+Tab!).
        let mut game_ui = CouchUi::new();
        let game_snap = GameSnapshot {
            game_title: Some("Alpenglow GP"),
            glyph_set: InputGlyphSet::StandardAbxy,
            game_audio: Some(GameAudio {
                volume_percent: 60,
                muted: false,
            }),
            latency: Some(LatencyState {
                preset: LatencyPresetChoice::Safe,
                audio_available: true,
                audio_target_ms: 80,
                audio_underrun_delta: Some(0),
                negotiated_present_mode: "Fifo",
                max_frame_latency: 2,
                selected_present_mode: PresentModeOption::Auto,
                supported_present_modes: &[PresentModeOption::Auto],
            }),
            ..GameSnapshot::default()
        };
        let _ = step_game(&mut game_ui, &game_snap);
        game_ui.set_quick_drawer_open(true);
        let _ = step_game(&mut game_ui, &game_snap);
        // Cycle Root -> SaveStates -> Display -> Audio via RB (NextTab).
        for _ in 0..3 {
            assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
            let _ = step_game(&mut game_ui, &game_snap);
        }

        // Walk Down to the Game Volume slider inside Quick Drawer Audio subview.
        let mut reached_rail_slider = false;
        for _ in 0..10 {
            assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Down));
            let _ = step_game(&mut game_ui, &game_snap);
            if game_ui.active_control_is_slider() {
                reached_rail_slider = true;
                break;
            }
        }
        assert!(
            reached_rail_slider,
            "D-pad Down in Quick Drawer Audio subview must reach Game Volume slider"
        );
        let rail_slider_id = game_ui
            .context()
            .memory(|m| m.focused())
            .expect("rail slider focused");
        assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let rail_frame = step_game(&mut game_ui, &game_snap);
        assert_eq!(
            game_ui.context().memory(|m| m.focused()),
            Some(rail_slider_id),
            "Right on Quick Drawer slider must keep focus on the slider (P1-3)"
        );
        assert!(
            rail_frame.commands.iter().any(|c| matches!(
                c,
                CouchCommand::GameAudio(GameAudioChange::Volume { percent: 61, .. })
            )),
            "Right on Quick Drawer Game Volume slider must emit Volume(61), got {:?}",
            rail_frame.commands
        );

        // Down moves to Mute toggle, then next Down lands on Audio Latency segmented choice (Safe | Low).
        let mut reached_latency = false;
        for _ in 0..6 {
            assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Down));
            let _ = step_game(&mut game_ui, &game_snap);
            if game_ui
                .focus_graph()
                .active_control_info()
                .is_some_and(|(_, c, _)| c.is_choice())
            {
                reached_latency = true;
                break;
            }
        }
        assert!(
            reached_latency,
            "D-pad Down in Quick Drawer Audio subview must reach Audio Latency segmented choice"
        );
        assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let latency_frame = step_game(&mut game_ui, &game_snap);
        assert!(
            latency_frame
                .commands
                .contains(&CouchCommand::SetLatencyPreset(LatencyPresetChoice::Low)),
            "Right on Quick Drawer Audio Latency segmented choice must select Low, got {:?}",
            latency_frame.commands
        );

        // 3. Home One Pad Controls (StickAndPak): Left/Right adjusts the Dead zone
        //    egui::Slider in place without tabbing away!
        let mut ctrl_ui = CouchUi::new();
        ctrl_ui.select_home_tab(HomeTab::Settings);
        ctrl_ui.set_controls_open(true);
        ctrl_ui.controls_state_mut().screen = crate::controls::OnePadScreen::StickAndPak;
        ctrl_ui.controls_state_mut().request_initial_focus = true;
        let mut insp = crate::controls::ControlsInspectorSnapshot::default();
        insp.ports[0].connected = true;
        insp.ports[0].detected_profile = crate::controls::ControllerProfile::PlayStation;
        insp.ports[0].effective_profile = crate::controls::ControllerProfile::PlayStation;
        insp.deadzone = 0.15;
        let mut ctrl_snap = sample_home(InputGlyphSet::ShapeButtons);
        ctrl_snap.controls_inspector = Some(insp);
        let _ = step_home(&mut ctrl_ui, &ctrl_snap);
        assert!(
            ctrl_ui.active_control_is_slider(),
            "StickAndPak initial focus must be recognized as a Slider"
        );
        let dz_slider_id = ctrl_ui
            .context()
            .memory(|m| m.focused())
            .expect("deadzone slider focused");
        assert!(ctrl_ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let dz_frame = step_home(&mut ctrl_ui, &ctrl_snap);
        assert_eq!(
            ctrl_ui.context().memory(|m| m.focused()),
            Some(dz_slider_id),
            "Right on Controls deadzone slider must keep focus on slider"
        );
        assert!(
            dz_frame
                .commands
                .iter()
                .any(|c| matches!(c, CouchCommand::SetStickDeadzonePercent(p) if *p > 15)),
            "Right on Controls deadzone slider must increase deadzone, got {:?}",
            dz_frame.commands
        );
    }

    #[test]
    fn fn64_1529_online_room_back_opens_leave_confirm_and_modals_have_zero_focus_traps() {
        use crate::couch::model::{MemberGame, RoomMember};

        let members = [
            RoomMember {
                id: 0,
                name: "Player 1",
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
                name: "Player 2",
                seat: Some(2),
                game: MemberGame::Ready,
                ping_ms: Some(18),
                me: false,
                host: false,
                chat_muted: false,
                ready: false,
                region: None,
            },
        ];
        let mut room_snap = sample_home(InputGlyphSet::ClassicSixButton);
        room_snap.room = Some(RoomInfo {
            code: "ROOM99",
            game: Some("Alpenglow GP"),
            is_host: true,
            members: &members,
            ..RoomInfo::default()
        });

        let mut ui = CouchUi::new();
        ui.select_home_tab(HomeTab::Multiplayer);
        let _ = step_home(&mut ui, &room_snap);
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
        assert!(!ui.room_leave_confirm_open());

        // 1. Pressing B while seated in Online Room does NOT silently tab-hop to Library!
        //    Instead it opens the RoomLeaveConfirm modal cleanly.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let confirm_frame = step_home(&mut ui, &room_snap);
        assert_eq!(
            ui.home_tab(),
            HomeTab::Multiplayer,
            "B inside active Online Room must NEVER silently abandon the room tab to Library"
        );
        assert!(
            ui.room_leave_confirm_open(),
            "B inside active Online Room must open Leave Room confirmation modal"
        );
        assert!(
            confirm_frame.commands.is_empty(),
            "opening Leave Room confirmation must not emit LeaveRoom before user confirms"
        );
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::ROOM_LEAVE_CONFIRM)
        );

        // L/R while Leave Confirm is open stays trapped (never sends Quick Chat or switches tabs).
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        let trapped = step_home(&mut ui, &room_snap);
        assert!(trapped.commands.is_empty());
        assert!(ui.room_leave_confirm_open());

        // Default initial focus is "Stay in Room": pressing A cancels cleanly without leaving!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let stayed = step_home(&mut ui, &room_snap);
        assert!(!ui.room_leave_confirm_open());
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
        assert!(stayed.commands.is_empty());

        // Open again with B -> Right to "Leave Room" -> A emits CouchCommand::LeaveRoom!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_home(&mut ui, &room_snap);
        assert!(ui.room_leave_confirm_open());
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let _ = step_home(&mut ui, &room_snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let left = step_home(&mut ui, &room_snap);
        assert!(!ui.room_leave_confirm_open());
        assert_eq!(left.commands, [CouchCommand::LeaveRoom]);

        // 2. Peer Options open: first B closes Peer Options without opening Leave Confirm.
        ui.home.staging.peer_options_member = Some(1);
        let _ = step_home(&mut ui, &room_snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_home(&mut ui, &room_snap);
        assert_eq!(ui.home.staging.peer_options_member, None);
        assert!(!ui.room_leave_confirm_open());
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
    }

    #[test]
    fn r1_b1_batched_activate_then_right_never_redirects_leave_room_confirm() {
        use crate::couch::model::{MemberGame, RoomMember};

        let members = [RoomMember {
            id: 0,
            name: "Player 1",
            seat: Some(1),
            game: MemberGame::Ready,
            ping_ms: None,
            me: true,
            host: true,
            chat_muted: false,
            ready: true,
            region: None,
        }];
        let mut room_snap = sample_home(InputGlyphSet::ClassicSixButton);
        room_snap.room = Some(RoomInfo {
            code: "BATCH1",
            game: Some("Alpenglow GP"),
            is_host: true,
            members: &members,
            ..RoomInfo::default()
        });

        let mut ui = CouchUi::new();
        ui.select_home_tab(HomeTab::Multiplayer);
        let _ = step_home(&mut ui, &room_snap);

        // Open Leave Room confirmation with default focus on "Stay in Room".
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_home(&mut ui, &room_snap);
        assert!(ui.room_leave_confirm_open());
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::ROOM_LEAVE_CONFIRM)
        );

        // Deliver Activate + Right in the same frame batch before run_home:
        // Right must NEVER retarget the queued Space onto "Leave Room".
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let f1 = step_home(&mut ui, &room_snap);
        let f2 = step_home(&mut ui, &room_snap);

        assert!(
            !ui.room_leave_confirm_open(),
            "Stay in Room activation must dismiss the confirmation modal"
        );
        assert!(
            !f1.commands.contains(&CouchCommand::LeaveRoom)
                && !f2.commands.contains(&CouchCommand::LeaveRoom),
            "batched Activate + Right must NEVER emit LeaveRoom; f1={:?}, f2={:?}",
            f1.commands,
            f2.commands
        );

        // Also verify batched Activate ("Stay in Room") + Back in the same frame:
        // closing the modal changes the active input layer, so the deferred Back
        // must be dropped and must NEVER replay against the lobby to reopen it!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_home(&mut ui, &room_snap);
        assert!(ui.room_leave_confirm_open());

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_home(&mut ui, &room_snap);
        let _ = step_home(&mut ui, &room_snap);
        assert!(
            !ui.room_leave_confirm_open(),
            "batched Stay + Back must close Leave Room confirm without replaying Back onto the lobby"
        );
    }

    #[test]
    fn r1_b2_popup_menu_traps_input_on_free_games_and_quick_drawer_and_restores_opener() {
        use crate::couch::model::{HomebrewCatalogState, HomebrewShelfUi, SaveChipChoice};

        let find_text = |frame: &CouchFrame, text: &str| -> Option<Pos2> {
            frame.full_output.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.visual_bounding_rect().center())
                }
                _ => None,
            })
        };

        // Part A: Free Games tab + Top Bar "Add ROM" popup menu.
        let mut hb_snap = sample_home(InputGlyphSet::StandardAbxy);
        hb_snap.homebrew = Some(HomebrewShelfUi {
            open: true,
            catalog: HomebrewCatalogState::Idle,
            entries: &[],
            busy_id: None,
            notice: None,
        });

        let mut ui = CouchUi::new();
        let _ = step_home(&mut ui, &hb_snap);
        assert!(ui.free_games_modal_open());

        // Move focus into the Top Bar and step onto the "Add ROM" menu button.
        let top_frame = step_home(&mut ui, &hb_snap);
        let add_rom_pos = find_text(&top_frame, "Add ROM").expect("Add ROM top-bar button visible");
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        let _ = step_home(&mut ui, &hb_snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut ui, &hb_snap);
        assert_eq!(ui.focus_graph().active_zone(), Some(FocusZoneId::HOME_TOP_BAR));

        let mut add_rom_opener = None;
        for _ in 0..12 {
            if let Some(fid) = ui.focus_graph().active_control() {
                if ui
                    .context()
                    .read_response(fid)
                    .is_some_and(|r| r.rect.expand(4.0).contains(add_rom_pos))
                {
                    add_rom_opener = Some(fid);
                    break;
                }
            }
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
            let _ = step_home(&mut ui, &hb_snap);
        }
        let add_rom_opener = add_rom_opener.expect("must reach Add ROM button on Free Games top bar");

        // Open the Add ROM popup menu via gamepad A.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let _ = step_home(&mut ui, &hb_snap);
        let _ = step_home(&mut ui, &hb_snap);
        assert!(
            egui::Popup::is_any_open(ui.context()),
            "activating Add ROM must open its foreground popup menu"
        );
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::POPUP_MENU),
            "open popup on Free Games must take exclusive POPUP_MENU ownership"
        );
        let popup_first = ui.focus_graph().active_control();

        // Down steps inside the popup menu (never drives Free Games underneath).
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        let _ = step_home(&mut ui, &hb_snap);
        assert_eq!(ui.focus_graph().active_zone(), Some(FocusZoneId::POPUP_MENU));
        assert_ne!(
            ui.focus_graph().active_control(),
            popup_first,
            "Down inside Add ROM popup must advance to the next popup item"
        );

        // R (NextTab) is trapped inside the popup — never switches Home tabs!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        let trapped = step_home(&mut ui, &hb_snap);
        assert!(
            !trapped.commands.contains(&CouchCommand::CloseFreeGames),
            "R inside popup on Free Games must not close Free Games or switch tabs, got {:?}",
            trapped.commands
        );
        assert!(egui::Popup::is_any_open(ui.context()));
        assert_eq!(ui.focus_graph().active_zone(), Some(FocusZoneId::POPUP_MENU));

        // B dismisses ONLY the popup, stays on Free Games, and restores opener focus.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let dismissed = step_home(&mut ui, &hb_snap);
        assert!(!egui::Popup::is_any_open(ui.context()));
        assert!(
            !dismissed.commands.contains(&CouchCommand::CloseFreeGames),
            "B dismissing Add ROM popup must keep Free Games open, got {:?}",
            dismissed.commands
        );
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_TOP_BAR),
            "dismissing Add ROM popup must restore focus to HOME_TOP_BAR"
        );
        assert_eq!(
            ui.focus_graph().active_control(),
            Some(add_rom_opener),
            "dismissing Add ROM popup must restore focus to the Add ROM opener"
        );

        // Pointer-open after focusing a DIFFERENT top-bar control with the gamepad,
        // with PointerMoved + click delivered in the SAME frame (no intervening hover
        // frame): must record Add ROM (not the stale pad focus) as opener!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Left));
        let _ = step_home(&mut ui, &hb_snap);
        let other_pad_control = ui.focus_graph().active_control();
        assert_ne!(other_pad_control, Some(add_rom_opener));
        ui.push_event(egui::Event::PointerMoved(add_rom_pos));
        ui.push_event(egui::Event::PointerButton {
            pos: add_rom_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        ui.push_event(egui::Event::PointerButton {
            pos: add_rom_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = step_home(&mut ui, &hb_snap);
        let _ = step_home(&mut ui, &hb_snap);
        assert!(egui::Popup::is_any_open(ui.context()));
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_home(&mut ui, &hb_snap);
        assert!(!egui::Popup::is_any_open(ui.context()));
        assert_eq!(
            ui.focus_graph().active_control(),
            Some(add_rom_opener),
            "same-frame pointer move+click on Add ROM must restore focus to Add ROM, not stale pad control"
        );

        // Part B: Quick Drawer Saves subview + Save Chip dropdown popup.
        let mut game_ui = CouchUi::new();
        let mut game_snap = sample_game(InputGlyphSet::StandardAbxy);
        game_snap.save_chip = Some("EEPROM 4K");
        game_snap.save_chip_choice = Some(SaveChipChoice::Auto);
        let _ = step_game(&mut game_ui, &game_snap);
        game_ui.open_saves_subview();
        let _ = step_game(&mut game_ui, &game_snap);
        assert_eq!(game_ui.drawer.quick_subview, QuickSubview::SaveStates);

        // Walk Down to the Save Chip dropdown and open it with Activate.
        let mut chip_opener = None;
        for _ in 0..24 {
            assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Down));
            let frame = step_game(&mut game_ui, &game_snap);
            if let Some(chip_pos) = find_text(&frame, SaveChipChoice::Auto.label()) {
                if let Some(fid) = game_ui.focus_graph().active_control() {
                    if game_ui
                        .context()
                        .read_response(fid)
                        .is_some_and(|r| r.rect.expand(4.0).contains(chip_pos))
                    {
                        chip_opener = Some(fid);
                        break;
                    }
                }
            }
        }
        let chip_opener = chip_opener.expect("must reach Save Chip dropdown in Quick Drawer Saves");

        assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let _ = step_game(&mut game_ui, &game_snap);
        let _ = step_game(&mut game_ui, &game_snap);
        assert!(
            egui::Popup::is_any_open(game_ui.context()),
            "activating Save Chip dropdown must open its popup menu"
        );
        assert_eq!(
            game_ui.focus_graph().active_zone(),
            Some(FocusZoneId::POPUP_MENU),
            "open Save Chip dropdown in Quick Drawer must exclusively own POPUP_MENU"
        );

        // R (NextTab) must NOT cycle Quick Drawer subviews beneath the open dropdown!
        assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::NextTab));
        let _ = step_game(&mut game_ui, &game_snap);
        assert_eq!(
            game_ui.drawer.quick_subview,
            QuickSubview::SaveStates,
            "R inside Quick Drawer dropdown must not cycle subviews"
        );
        assert!(egui::Popup::is_any_open(game_ui.context()));

        // B closes ONLY the dropdown, keeping Quick Drawer open on SaveStates
        // and restoring focus right back to the Save Chip dropdown opener.
        assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_game(&mut game_ui, &game_snap);
        assert!(!egui::Popup::is_any_open(game_ui.context()));
        assert!(game_ui.quick_drawer_open());
        assert_eq!(
            game_ui.drawer.quick_subview,
            QuickSubview::SaveStates,
            "B dismissing Quick Drawer dropdown must not unwind SaveStates subview"
        );
        assert_eq!(
            game_ui.focus_graph().active_zone(),
            Some(FocusZoneId::SAVES),
            "dismissing Save Chip dropdown must restore focus to SAVES zone"
        );
        assert_eq!(
            game_ui.focus_graph().active_control(),
            Some(chip_opener),
            "dismissing Save Chip dropdown must restore focus to the Save Chip opener"
        );

        // Reopen Save Chip dropdown, then send Activate + Back in a single batch:
        // Activate selects an option and closes the popup, so the deferred Back
        // (scoped to PopupMenu) must be dropped and NEVER unwind SaveStates to Root!
        assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let _ = step_game(&mut game_ui, &game_snap);
        let _ = step_game(&mut game_ui, &game_snap);
        assert!(egui::Popup::is_any_open(game_ui.context()));
        assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Down));
        let _ = step_game(&mut game_ui, &game_snap);

        assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        assert!(game_ui.handle_gamepad_nav(GamepadNavEvent::Back));
        let _ = step_game(&mut game_ui, &game_snap);
        let _ = step_game(&mut game_ui, &game_snap);
        assert!(!egui::Popup::is_any_open(game_ui.context()));
        assert!(game_ui.quick_drawer_open());
        assert_eq!(
            game_ui.drawer.quick_subview,
            QuickSubview::SaveStates,
            "batched Activate + Back on Save Chip dropdown must NOT unwind SaveStates to Root"
        );
    }

    #[test]
    fn r1_b3_unfocused_activate_on_other_home_tabs_focuses_body_never_clicks_library() {
        use crate::couch::model::{HomebrewCatalogState, HomebrewShelfUi, MemberGame, RoomMember};

        let mut ui = CouchUi::new();
        let snap = sample_home(InputGlyphSet::StandardAbxy);
        let _ = step_home(&mut ui, &snap);
        assert_eq!(ui.home_tab(), HomeTab::Library);

        // 1. Library -> L (PrevTab) -> Settings -> render -> A with no prior focus.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(ui.home_tab(), HomeTab::Settings);
        assert_eq!(ui.focus_graph().active_control(), None);

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(
            ui.home_tab(),
            HomeTab::Settings,
            "unfocused A on Settings must NEVER silently activate Library"
        );
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_SETTINGS),
            "unfocused A on Settings must establish focus in HOME_SETTINGS body"
        );

        // 2. Free Games tab -> render -> A with no prior focus.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab)); // -> Library
        let _ = step_home(&mut ui, &snap);
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab)); // -> Free Games
        let mut hb_snap = sample_home(InputGlyphSet::StandardAbxy);
        hb_snap.homebrew = Some(HomebrewShelfUi {
            open: true,
            catalog: HomebrewCatalogState::Idle,
            entries: &[],
            busy_id: None,
            notice: None,
        });
        let _ = step_home(&mut ui, &hb_snap);
        assert!(ui.free_games_modal_open());
        assert_eq!(ui.focus_graph().active_control(), None);

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let fg_frame = step_home(&mut ui, &hb_snap);
        assert!(
            ui.free_games_modal_open()
                && !fg_frame.commands.contains(&CouchCommand::CloseFreeGames),
            "unfocused A on Free Games must NEVER activate Library, got {:?}",
            fg_frame.commands
        );
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::FREE_GAMES_MODAL),
            "unfocused A on Free Games must establish body focus"
        );

        // 3. Online browser -> render -> A with no prior focus.
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::NextTab)); // -> Online
        let _ = step_home(&mut ui, &snap);
        assert_eq!(ui.home_tab(), HomeTab::Multiplayer);
        assert_eq!(ui.focus_graph().active_control(), None);

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let _ = step_home(&mut ui, &snap);
        assert_eq!(
            ui.home_tab(),
            HomeTab::Multiplayer,
            "unfocused A on Online browser must NEVER activate Library"
        );
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_MULTIPLAYER)
        );

        // 4. Seated Online Room -> render -> A with no prior focus.
        let members = [RoomMember {
            id: 0,
            name: "Player 1",
            seat: Some(1),
            game: MemberGame::Ready,
            ping_ms: None,
            me: true,
            host: true,
            chat_muted: false,
            ready: true,
            region: None,
        }];
        let mut room_snap = sample_home(InputGlyphSet::StandardAbxy);
        room_snap.room = Some(RoomInfo {
            code: "ROOM03",
            game: Some("Alpenglow GP"),
            is_host: true,
            members: &members,
            ..RoomInfo::default()
        });
        ui.release_focus();
        let _ = step_home(&mut ui, &room_snap);
        assert_eq!(ui.focus_graph().active_control(), None);

        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Activate));
        let _ = step_home(&mut ui, &room_snap);
        assert_eq!(
            ui.home_tab(),
            HomeTab::Multiplayer,
            "unfocused A inside seated Online Room must NEVER activate Library"
        );
        assert_eq!(
            ui.focus_graph().active_zone(),
            Some(FocusZoneId::HOME_ROOM)
        );
    }

    #[test]
    fn r1_b4_pointer_handoff_to_segmented_choice_selects_on_right_in_release_mode() {
        use crate::couch::model::{GameAspect, HomeSettingsUi, LatencyPresetChoice};

        let find_text = |frame: &CouchFrame, text: &str| -> Option<Pos2> {
            frame.full_output.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.visual_bounding_rect().center())
                }
                _ => None,
            })
        };

        let mut ui = CouchUi::new();
        ui.select_home_tab(HomeTab::Settings);
        let mut settings_snap = sample_home(InputGlyphSet::StandardAbxy);
        settings_snap.home_settings = Some(HomeSettingsUi {
            aspect: GameAspect::FourThree,
            volume_percent: 80,
            latency_preset: LatencyPresetChoice::Safe,
            ..HomeSettingsUi::default()
        });
        let frame = step_home(&mut ui, &settings_snap);
        let four_three_pos = find_text(&frame, "4:3").expect("4:3 Aspect Ratio pill visible");

        // Move the pointer directly onto the unfocused 4:3 pill (Pointer mode).
        ui.push_event(egui::Event::PointerMoved(four_three_pos));
        let _ = step_home(&mut ui, &settings_snap);
        assert_eq!(ui.focus_input_mode(), FocusInputMode::Pointer);
        assert_eq!(ui.context().memory(|m| m.focused()), None);

        // Directional handoff acquires the hovered 4:3 pill via deferred focus,
        // so egui emits OutputEvent::FocusGained(SelectableLabel) even in release!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        let _ = step_home(&mut ui, &settings_snap);
        assert!(
            ui.focus_graph()
                .active_control_info()
                .is_some_and(|(_, ctrl, _)| ctrl.is_choice()),
            "pointer-to-gamepad handoff onto 4:3 pill must record FocusControlKind::Choice even in release; focused_kind={:?}, active_info={:?}",
            ui.focused_widget_kind,
            ui.focus_graph().active_control_info()
        );

        // Pressing Right immediately steps 4:3 -> 16:9 and emits SetAspect(Wide16x9)!
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let aspect_frame = step_home(&mut ui, &settings_snap);
        assert!(
            aspect_frame
                .commands
                .contains(&CouchCommand::SetAspect(GameAspect::Wide16x9)),
            "Right after pointer handoff onto 4:3 pill must emit SetAspect(Wide16x9), got {:?}",
            aspect_frame.commands
        );

        // Same-batch handoff test: hover unfocused 4:3 pill, then deliver BOTH
        // Down + Right before any intervening run_home frame (release-mode test!).
        let mut batch_ui = CouchUi::new();
        batch_ui.select_home_tab(HomeTab::Settings);
        let batch_frame = step_home(&mut batch_ui, &settings_snap);
        let batch_four_three =
            find_text(&batch_frame, "4:3").expect("4:3 pill visible in batch test");
        batch_ui.push_event(egui::Event::PointerMoved(batch_four_three));
        let _ = step_home(&mut batch_ui, &settings_snap);
        assert_eq!(batch_ui.focus_input_mode(), FocusInputMode::Pointer);
        assert_eq!(batch_ui.context().memory(|m| m.focused()), None);

        assert!(batch_ui.handle_gamepad_nav(GamepadNavEvent::Down));
        assert!(batch_ui.handle_gamepad_nav(GamepadNavEvent::Right));
        let bf1 = step_home(&mut batch_ui, &settings_snap);
        let bf2 = step_home(&mut batch_ui, &settings_snap);
        assert!(
            bf1.commands
                .contains(&CouchCommand::SetAspect(GameAspect::Wide16x9))
                || bf2
                    .commands
                    .contains(&CouchCommand::SetAspect(GameAspect::Wide16x9)),
            "same-batch Down + Right pointer handoff onto 4:3 pill must emit SetAspect(Wide16x9) even in release; bf1={:?}, bf2={:?}",
            bf1.commands,
            bf2.commands
        );
    }

    #[test]
    fn r1_b5_highlighted_text_edit_paints_visible_focus_ring_without_trapping() {
        use crate::couch::model::{GameSettingsModalState, SaveChipChoice};

        let mut ui = CouchUi::new();
        let mut snap = sample_home(InputGlyphSet::StandardAbxy);
        snap.game_settings = Some(GameSettingsModalState {
            game_id: "alpenglow",
            title: "Alpenglow GP",
            raw_title: Some("ALPENGLOW GP"),
            genre: Some("Racing"),
            custom_title: None,
            custom_genre: None,
            rom_sha256: Some("abc123"),
            save_file_summary: "No save files yet",
            save_chip: SaveChipChoice::Auto,
            detected_save_chip: Some("EEPROM 4K"),
            in_room: false,
            notice: None,
            cheats: None,
            native: NativeStatus::InstantReady,
            engine_unavailable_note: None,
        });
        let _ = step_home(&mut ui, &snap);

        // Navigate Down onto the Title TextEdit WITHOUT pressing A.
        let mut title_rect = None;
        for _ in 0..8 {
            assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
            let frame = step_home(&mut ui, &snap);
            if let Some((_, ctrl, Some(rect))) = ui.focus_graph().active_control_info() {
                if ctrl.is_text_edit {
                    title_rect = Some((rect, frame));
                    break;
                }
            }
        }
        let (title_rect, frame) =
            title_rect.expect("D-pad Down in Game Settings must highlight the Title TextEdit");

        // Verify TextEdit is highlighted (not trapped in editing mode, egui focus surrendered).
        assert!(!ui.wants_keyboard_input());
        assert!(!ui.focus_graph().trap_guard().is_editing());
        assert_eq!(ui.context().memory(|m| m.focused()), None);

        // Inspect painted shapes to prove a visible FOCUS_RING stroke frames the Title field.
        fn shape_has_focus_ring(shape: &egui::epaint::Shape, target: Rect) -> bool {
            match shape {
                egui::epaint::Shape::Rect(rs) => {
                    rs.stroke.color == crate::couch::theme::FOCUS_RING
                        && rs.stroke.width > 0.0
                        && rs.rect.expand(4.0).intersects(target)
                }
                egui::epaint::Shape::Vec(list) => {
                    list.iter().any(|s| shape_has_focus_ring(s, target))
                }
                _ => false,
            }
        }
        let painted_ring = frame
            .full_output
            .shapes
            .iter()
            .any(|cs| shape_has_focus_ring(&cs.shape, title_rect));
        assert!(
            painted_ring,
            "highlighted Title TextEdit at {:?} must paint a visible FOCUS_RING stroke even while egui focus is surrendered",
            title_rect
        );

        // Pressing Down once more cleanly leaves the Title field without trapping.
        let title_id = ui.focus_graph().active_control();
        assert!(ui.handle_gamepad_nav(GamepadNavEvent::Down));
        let _ = step_home(&mut ui, &snap);
        assert_ne!(
            ui.focus_graph().active_control(),
            title_id,
            "Down must leave highlighted Title TextEdit cleanly"
        );

        // Also verify raw Library Top Bar search TextEdit paints a visible
        // FOCUS_RING stroke when highlighted (after exiting text editing while
        // the search query is non-empty).
        let mut search_ui = CouchUi::new();
        let lib_snap = sample_home(InputGlyphSet::StandardAbxy);
        search_ui.home.search_open = true;
        search_ui.set_search_query("Alpen");
        let _ = step_home(&mut search_ui, &lib_snap);

        // Navigate Shelf -> Filter Row -> Top Bar, then step Right onto Search field.
        assert!(search_ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut search_ui, &lib_snap);
        assert!(search_ui.handle_gamepad_nav(GamepadNavEvent::Up));
        let _ = step_home(&mut search_ui, &lib_snap);

        let mut search_hit = None;
        for _ in 0..14 {
            if let Some((z, ctrl, Some(rect))) = search_ui.focus_graph().active_control_info() {
                if z == FocusZoneId::HOME_TOP_BAR && ctrl.is_text_edit {
                    let sframe = step_home(&mut search_ui, &lib_snap);
                    search_hit = Some((rect, sframe));
                    break;
                }
            }
            assert!(search_ui.handle_gamepad_nav(GamepadNavEvent::Right));
            let _ = step_home(&mut search_ui, &lib_snap);
        }
        let (search_rect, sframe) =
            search_hit.expect("Right in Top Bar must highlight the raw Library search TextEdit");
        assert!(!search_ui.wants_keyboard_input());
        assert!(
            sframe
                .full_output
                .shapes
                .iter()
                .any(|cs| shape_has_focus_ring(&cs.shape, search_rect)),
            "highlighted raw Library search TextEdit at {:?} must paint a visible FOCUS_RING stroke",
            search_rect
        );
    }
}

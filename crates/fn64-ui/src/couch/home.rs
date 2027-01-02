//! The Home view: Cinema Gallery Library Shell, Online Lobby, Settings, and Add ROM.

use std::path::PathBuf;
use std::time::Instant;

use egui::{Align2, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::cover::{paint_game_cover_rounded, CoverTextureCache};
use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::free_games_modal::FreeGamesModalState;
use super::ftue::{self, FtueViewState};
use super::glyphs::UiAction;
use super::icons::{paint_icon, Icon};
use super::join_modal::{
    invite_layout, parse_preview, preview_error_message, JoinModalState, PreviewResult,
};
use super::model::{
    BuildCenterUi, BuildConcurrency, BuildQueueUi, BuildTrialUi, CouchCommand,
    CouchGame, CouchHomeSnapshot, EngineMode, EnginePillTone, EngineStatusPill, GameAspect,
    GameAudioChange, GameSettingsModalState, HomeSettingsUi, HomeTab, InputGlyphSet,
    LatencyPresetChoice, LaunchCard, LaunchStage, ModProfilePreviewUi, NativeSetupState,
    NativeSetupUi, NativeStatus, OpenRoomItem,
    OpenRoomStatus, SaveChipChoice, ViewFilter, LOCAL_RELAY_URL, PRODUCTION_RELAY_URL,
};
use super::profile_picker::{draw_compact_avatar_chip, UserProfile};
use super::room::{draw_lobby, RoomStagingState};
use super::theme::{
    display_font, mono_medium, mono_semibold, ui_medium, ui_regular, ui_semibold, UiScaleMode,
    ALERT, ALERT_BG_HOVER, BUILDING, CTA_BG, CTA_FG, DOCK_BG, FOCUS_RING, FORM_INPUT_HEIGHT,
    FORM_RADIUS_CONTROL, HAIRLINE, HAIRLINE_STRONG, HOME_BG, HOME_FOCUS_RING, RAIL_CARD_BG,
    RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY, TOPBAR_BG,
};
use super::widgets::{
    build_progress_bar, card_frame, child_at, drop_zone, elevated_card_frame, form_compact_button,
    form_compact_button_enabled, form_disclosure, form_menu_row, form_primary_button,
    form_secondary_button, form_segmented, form_slider_row_with_action, form_text_input,
    form_text_input_id, form_toggle_row, hline, native_status, paint_focus_ring,
    paint_focus_ring_with_radius, primary_button, secondary_button, status_dot,
    FormMenuRowOptions, FormSegmentedOptions, FormSliderOptions, FormTextInputOptions,
    FormToggleOptions, BUILD_NATIVE, STOP_NATIVE,
};
use crate::controls::glyphs::{
    paint_n64_button_badge, paint_ps_shape, PsShape, PS_CIRCLE_RED, PS_CROSS_BLUE, PS_SQUARE_PINK,
};
use crate::controls::model::{visible_couch_presets_for_profile, ControllerProfile};
use crate::model::N64Button;

const TOP_BAR_DESKTOP: f32 = 56.0;
const TOP_BAR_COMPACT: f32 = 46.0;
const FILTER_ROW_DESKTOP: f32 = 40.0;
const FILTER_ROW_COMPACT: f32 = 36.0;
const DOCK_ZONE_DESKTOP: f32 = 112.0;
const DOCK_ZONE_COMPACT: f32 = 88.0;
const COMPACT_WIDTH_THRESHOLD: f32 = 960.0;
const SETTINGS_TWO_COL_THRESHOLD: f32 = 920.0;
const LOBBY_WRAP_THRESHOLD: f32 = 720.0;
const OVERLAY_CARD_MAX_WIDTH: f32 = 960.0;
const DEADZONE_MIN_PERCENT: u8 = 5;
const DEADZONE_MAX_PERCENT: u8 = 25;
const FOCUS_GLIDE_SECS: f32 = 0.14;

const SEARCH_CHAR_LIMIT: usize = 80;
/// A room link holds the relay URL and a join key besides the code.
const JOIN_CHAR_LIMIT: usize = 512;
const NAME_CHAR_LIMIT: usize = 24;
const TITLE_CHAR_LIMIT: usize = 96;
const GENRE_CHAR_LIMIT: usize = 40;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum RoomPrivacy {
    InviteOnly,
    #[default]
    Unlisted,
    Public,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum OnlineLobbyFilter {
    #[default]
    AllRooms,
    MatchingRoms,
    OpenSlots,
}

impl OnlineLobbyFilter {
    const ALL: [Self; 3] = [Self::AllRooms, Self::MatchingRoms, Self::OpenSlots];

    const fn label(self) -> &'static str {
        match self {
            Self::AllRooms => "All Rooms",
            Self::MatchingRoms => "Matching ROMs",
            Self::OpenSlots => "Open Slots",
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) enum LibraryFilter {
    #[default]
    All,
    Favorites,
    Genre(String),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum LibrarySort {
    #[default]
    Recent,
    Alphabetical,
    Favorites,
}

impl LibrarySort {
    pub(super) const ALL: [Self; 3] = [Self::Recent, Self::Alphabetical, Self::Favorites];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Recent => "Recent",
            Self::Alphabetical => "A-Z",
            Self::Favorites => "Favorites",
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct HomeFrameOutcome {
    pub ptt_held: bool,
    pub open_profile_picker: bool,
}

#[derive(Debug, Default)]
pub(super) struct HomeState {
    pub tab: HomeTab,
    /// Selection index inside the currently filtered shelf slice.
    pub selected: usize,
    /// Player's preferred game identity, preserved across temporary filter hides
    /// so clearing the filter restores the exact same game.
    pub preferred_id: Option<String>,
    /// Currently active visible game identity inside the filtered shelf slice,
    /// used by Online Host and preserved across reorders while filtered.
    pub active_id: Option<String>,
    /// Case-insensitive multi-term filter applied to the current shelf.
    pub search_query: String,
    /// Whether the quiet top-bar search field is expanded.
    pub search_open: bool,
    /// Requests keyboard focus for the top-bar search input on the next frame.
    pub focus_search_next_frame: bool,
    /// Legacy programmatic shortcut filter showing only recently played games.
    pub recent_only: bool,
    /// Active Library filter pill (`All`, `Favorites`, or a dynamic genre).
    pub filter: LibraryFilter,
    /// Active Library sort order (`Recent`, `A-Z`, `Favorites`).
    pub sort: LibrarySort,
    /// Distinct genres discovered in the most recent Library snapshot.
    pub available_genres: Vec<String>,
    /// Column count painted on the last Library cover grid frame.
    pub last_grid_columns: usize,
    /// Whether the focused game's Options popover is open.
    pub options_open: bool,
    /// Whether the top-down Native Build Queue drawer/panel is open.
    pub build_queue_open: bool,
    /// Whether the full-screen Comp B + Comp C Controls Inspector is open.
    pub controls_open: bool,
    /// Presentation state for the full-screen Controls Inspector.
    pub controls_state: crate::controls::ControlsInspectorState,
    /// Active rebind capture slot inside the Home Controls Inspector.
    pub controls_capture: Option<crate::model::Capture>,
    /// Tracks which game id the inline rename/genre edit buffers belong to.
    options_edit_game_id: Option<String>,
    options_title_buf: String,
    options_genre_buf: String,
    /// Tracks which game id the GameSettings panel edit buffers belong to.
    settings_edit_game_id: Option<String>,
    settings_title_buf: String,
    settings_genre_buf: String,
    /// Whether the tucked-away Advanced / Compatibility Fallback section is expanded.
    pub(super) game_settings_advanced_open: bool,
    /// GPU texture cache for opt-in local custom cover images.
    pub cover_cache: CoverTextureCache,
    /// Animated focus ring glide state (`140 ms` `ease_out_cubic`).
    focus_ring_from: Option<Rect>,
    focus_ring_target: Option<Rect>,
    focus_ring_started: Option<Instant>,
    /// Set when the selection moved without the pointer.
    pub reveal_selected: bool,
    pub join_code: String,
    pub player_name: String,
    pub relay_url: String,
    privacy: RoomPrivacy,
    /// Online Lobby browser filter (`All Rooms`, `Matching ROMs`, `Open Slots`).
    pub lobby_filter: OnlineLobbyFilter,
    /// Highlighted room row index inside the filtered Online Lobby browser.
    pub lobby_selected: usize,
    /// Whether the inline Create Room panel is expanded on the Online tab.
    pub create_room_open: bool,
    /// Pre-game room staging state (selected seat, Peer Options tray, Quick Chat).
    pub staging: RoomStagingState,
    /// Deferred shortcut flags triggered from `CouchUi` keyboard/gamepad events.
    pub pending_toggle_peer_options: bool,
    pub pending_send_quick_chat: bool,
    pub pending_cycle_quick_chat: bool,
    pub chat_input: String,
    /// Multiline `.gs` cheat paste buffer for the Home per-game settings panel.
    pub cheat_input: String,
    /// Settings Audio volume slider id for gamepad Left/Right stepping.
    pub volume_slider: Option<egui::Id>,
    /// Last relay URL committed via Enter, blur, or preset click.
    last_committed_relay_url: String,
    /// Last `continue_game_id` automatically applied on initial launch (`#1257`).
    applied_continue_id: Option<String>,
    /// Persistent state for the welcome view (`#1272`).
    pub ftue: FtueViewState,
    /// Persistent state for the Frictionless Join Room modal.
    pub join_modal: JoinModalState,
    /// Persistent state for the Free Open-Source Games modal.
    pub free_games_modal: FreeGamesModalState,
    /// Per-frame dual-input focus graph across top bar, filter, library, and lobby zones.
    pub focus: FocusGraph,
    /// True when any top-bar widget (tab, Search, Add ROM, Profile chip) owns
    /// focus this frame; suppresses the Library shelf cover focus ring so only
    /// one focus ring is ever shown.
    pub top_bar_owns_focus: bool,
    /// Tracks which launch card stage (`Some(false)` = building, `Some(true)` =
    /// stopped) already applied its initial focus transition.
    launch_focus_stage: Option<bool>,
}

impl HomeState {
    pub(super) fn has_active_filter(&self) -> bool {
        self.recent_only
            || self.filter != LibraryFilter::All
            || !self.search_query.trim().is_empty()
    }

    pub(super) fn clear_filter(&mut self) {
        self.search_query.clear();
        self.search_open = false;
        self.recent_only = false;
        self.filter = LibraryFilter::All;
    }

    pub(super) fn grid_columns(&self) -> usize {
        self.last_grid_columns.max(1)
    }

    /// Cycle through `All -> Favorites -> <dynamic genres...>` using LB/RB.
    #[allow(dead_code)] // L/R now switches top-level Home tabs (#1529); retained for PR 3 legend cleanup.
    pub(super) fn cycle_filter(&mut self, forward: bool) {
        let mut choices: Vec<LibraryFilter> = Vec::with_capacity(2 + self.available_genres.len());
        choices.push(LibraryFilter::All);
        choices.push(LibraryFilter::Favorites);
        for genre in &self.available_genres {
            choices.push(LibraryFilter::Genre(genre.clone()));
        }
        let current = choices
            .iter()
            .position(|choice| match (choice, &self.filter) {
                (LibraryFilter::All, LibraryFilter::All) => true,
                (LibraryFilter::Favorites, LibraryFilter::Favorites) => true,
                (LibraryFilter::Genre(a), LibraryFilter::Genre(b)) => a.eq_ignore_ascii_case(b),
                _ => false,
            })
            .unwrap_or(0);
        let step = if forward { 1 } else { choices.len() - 1 };
        self.filter = choices[(current + step) % choices.len()].clone();
        self.options_open = false;
    }

    fn sync_available_genres(&mut self, games: &[CouchGame<'_>]) {
        self.available_genres = collect_library_genres(games);
        if let LibraryFilter::Genre(active) = &self.filter {
            if !self
                .available_genres
                .iter()
                .any(|g| g.eq_ignore_ascii_case(active))
            {
                self.filter = LibraryFilter::All;
            }
        }
    }

    fn sync_options_buffers(&mut self, game: &CouchGame<'_>) {
        if self.options_edit_game_id.as_deref() != Some(game.id) {
            self.options_edit_game_id = Some(game.id.to_owned());
            self.options_title_buf = game.title.to_owned();
            self.options_genre_buf = game.genre.unwrap_or("").to_owned();
        }
    }

    fn sync_settings_buffers(&mut self, settings: &GameSettingsModalState<'_>) {
        if self.settings_edit_game_id.as_deref() != Some(settings.game_id) {
            self.settings_edit_game_id = Some(settings.game_id.to_owned());
            self.settings_title_buf = settings
                .custom_title
                .unwrap_or(settings.title)
                .to_owned();
            self.settings_genre_buf = settings
                .custom_genre
                .or(settings.genre)
                .unwrap_or("")
                .to_owned();
            self.game_settings_advanced_open = false;
        }
    }

    fn animate_focus_ring(&mut self, ctx: &egui::Context, target: Rect) -> Rect {
        match self.focus_ring_target {
            None => {
                self.focus_ring_target = Some(target);
                self.focus_ring_from = Some(target);
                self.focus_ring_started = None;
                target
            }
            Some(prev_target) if (prev_target.min - target.min).length_sq() > 2.0 => {
                let current = self.current_focus_ring(prev_target);
                self.focus_ring_from = Some(current);
                self.focus_ring_target = Some(target);
                self.focus_ring_started = Some(Instant::now());
                ctx.request_repaint();
                current
            }
            Some(_) => {
                self.focus_ring_target = Some(target);
                if let Some(started) = self.focus_ring_started {
                    let raw = (started.elapsed().as_secs_f32() / FOCUS_GLIDE_SECS).clamp(0.0, 1.0);
                    if raw < 1.0 {
                        ctx.request_repaint();
                    } else {
                        self.focus_ring_from = Some(target);
                        self.focus_ring_started = None;
                    }
                    self.current_focus_ring(target)
                } else {
                    target
                }
            }
        }
    }

    fn current_focus_ring(&self, fallback: Rect) -> Rect {
        let (Some(from), Some(started)) = (self.focus_ring_from, self.focus_ring_started) else {
            return fallback;
        };
        let raw = (started.elapsed().as_secs_f32() / FOCUS_GLIDE_SECS).clamp(0.0, 1.0);
        let t = 1.0 - (1.0 - raw).powi(3);
        let lerp_pos =
            |a: Pos2, b: Pos2| egui::pos2(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
        Rect::from_min_max(
            lerp_pos(from.min, fallback.min),
            lerp_pos(from.max, fallback.max),
        )
    }
}

/// Collect unique non-empty genres actually present in `games`, deduplicated
/// case-insensitively and sorted alphabetically for stable pill order.
pub(super) fn collect_library_genres(games: &[CouchGame<'_>]) -> Vec<String> {
    let mut genres: Vec<String> = Vec::new();
    for game in games {
        let Some(raw) = game.genre else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !genres.iter().any(|g| g.eq_ignore_ascii_case(trimmed)) {
            genres.push(trimmed.to_owned());
        }
    }
    genres.sort_by_key(|a| a.to_ascii_lowercase());
    genres
}

fn matches_shelf_filter(
    game: &CouchGame<'_>,
    query: &str,
    recent_only: bool,
    filter: &LibraryFilter,
) -> bool {
    if recent_only && !game.recent {
        return false;
    }
    match filter {
        LibraryFilter::All => {}
        LibraryFilter::Favorites => {
            if !game.favorite {
                return false;
            }
        }
        LibraryFilter::Genre(target) => {
            let matches = game
                .genre
                .map(str::trim)
                .is_some_and(|g| g.eq_ignore_ascii_case(target));
            if !matches {
                return false;
            }
        }
    }
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    let title = game.title.to_ascii_lowercase();
    let raw_title = game.raw_title.map(str::to_ascii_lowercase);
    let genre = game.genre.map(str::to_ascii_lowercase);
    let disambiguator = game.disambiguator.map(str::to_ascii_lowercase);
    let detail = game.detail.map(str::to_ascii_lowercase);
    query.split_whitespace().all(|term| {
        let term = term.to_ascii_lowercase();
        title.contains(&term)
            || raw_title.as_ref().is_some_and(|text| text.contains(&term))
            || genre.as_ref().is_some_and(|text| text.contains(&term))
            || disambiguator
                .as_ref()
                .is_some_and(|text| text.contains(&term))
            || detail.as_ref().is_some_and(|text| text.contains(&term))
    })
}

/// Indices into `games` that match the current shelf filter and sort order.
pub(super) fn filtered_indices(
    games: &[CouchGame<'_>],
    query: &str,
    recent_only: bool,
    filter: &LibraryFilter,
    sort: LibrarySort,
) -> Vec<usize> {
    let mut visible: Vec<usize> = games
        .iter()
        .enumerate()
        .filter_map(|(index, game)| {
            matches_shelf_filter(game, query, recent_only, filter).then_some(index)
        })
        .collect();
    match sort {
        LibrarySort::Recent => {}
        LibrarySort::Alphabetical => {
            visible.sort_by(|&a, &b| {
                games[a]
                    .title
                    .to_ascii_lowercase()
                    .cmp(&games[b].title.to_ascii_lowercase())
                    .then_with(|| a.cmp(&b))
            });
        }
        LibrarySort::Favorites => {
            visible.sort_by(|&a, &b| {
                games[b]
                    .favorite
                    .cmp(&games[a].favorite)
                    .then_with(|| a.cmp(&b))
            });
        }
    }
    visible
}

/// Keep selection pinned to `state.preferred_id` when that game is visible;
/// while a filter temporarily hides `preferred_id`, pin the visible fallback
/// by `state.active_id` so host reorders never drift and Online Host always
/// targets the displayed game.
pub(super) fn resolve_selection(games: &[CouchGame<'_>], visible: &[usize], state: &mut HomeState) {
    if let Some(id) = state.preferred_id.as_deref() {
        if let Some(pos) = visible.iter().position(|&idx| games[idx].id == id) {
            state.selected = pos;
            state.active_id = Some(id.to_owned());
            return;
        }
        if !games.iter().any(|game| game.id == id) {
            state.preferred_id = None;
        }
    }
    if visible.is_empty() {
        state.selected = 0;
        state.active_id = None;
        return;
    }
    if let Some(active) = state.active_id.as_deref() {
        if let Some(pos) = visible.iter().position(|&idx| games[idx].id == active) {
            state.selected = pos;
            return;
        }
    }
    state.selected = state.selected.min(visible.len() - 1);
    let active = games[visible[state.selected]].id.to_owned();
    state.active_id = Some(active.clone());
    if state.preferred_id.is_none() {
        state.preferred_id = Some(active);
    }
}

fn grid_columns_for_width(screen_width: f32) -> usize {
    if screen_width >= 1000.0 {
        4
    } else if screen_width >= 620.0 {
        3
    } else {
        2
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_home(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    scale_mode: &mut UiScaleMode,
    hovering_file: bool,
    notice: Option<&str>,
    active_profile: Option<&UserProfile>,
    active_photo: Option<egui::TextureId>,
    commands: &mut Vec<CouchCommand>,
) -> HomeFrameOutcome {
    let mut outcome = HomeFrameOutcome::default();
    if snapshot.launch.is_none() {
        if let Some(ftue_state) = &snapshot.ftue {
            if ftue_state.visible
                && ftue::draw_with_games(
                    ui,
                    ftue_state,
                    snapshot.games,
                    hovering_file,
                    &mut state.ftue,
                    commands,
                )
            {
                return outcome;
            }
        }
    }

    state.focus.begin_frame();
    state.volume_slider = None;
    state.sync_available_genres(snapshot.games);

    let screen = ui.ctx().content_rect();
    let compact = screen.width() < COMPACT_WIDTH_THRESHOLD;
    let pad_x = if compact { 22.0 } else { 32.0 };
    let top_bar_h = if compact {
        TOP_BAR_COMPACT
    } else {
        TOP_BAR_DESKTOP
    };

    ui.painter()
        .rect_filled(screen, CornerRadius::ZERO, HOME_BG);

    let mut visible = filtered_indices(
        snapshot.games,
        &state.search_query,
        state.recent_only,
        &state.filter,
        state.sort,
    );
    if let Some(continue_id) = snapshot.continue_game_id {
        if state.applied_continue_id.as_deref() != Some(continue_id) {
            if let Some(pos) = visible.iter().position(|&idx| {
                let g = &snapshot.games[idx];
                g.id == continue_id && g.available
            }) {
                state.selected = pos;
                state.preferred_id = Some(continue_id.to_owned());
                state.active_id = Some(continue_id.to_owned());
                state.applied_continue_id = Some(continue_id.to_owned());
            }
        }
    }
    resolve_selection(snapshot.games, &visible, state);

    // Full-screen Concept 1 ("One Pad") Controls screen: renders cleanly over
    // the calm Obsidian Cinema canvas with ONLY `FocusZoneId::CONTROLLERS`
    // registered so focus and gamepad inputs never leak to the navbar or shelf.
    if state.controls_open
        && snapshot.launch.is_none()
        && snapshot.mod_profile_preview.is_none()
        && snapshot.game_settings.is_none()
    {
        let pad_h = if screen.width() < 920.0 { 28.0 } else { 44.0 };
        let pad_v = if screen.height() < 560.0 { 18.0 } else { 28.0 };
        let canvas = screen.shrink2(Vec2::new(pad_h, pad_v));
        let mut body_ui = child_at(ui, canvas);
        draw_home_controls_inspector(&mut body_ui, snapshot, state, commands);
        return outcome;
    }

    let top = Rect::from_min_size(screen.min, Vec2::new(screen.width(), top_bar_h));
    outcome.open_profile_picker = draw_top_bar(
        &mut child_at(ui, top),
        top,
        compact,
        pad_x,
        snapshot,
        state,
        active_profile,
        active_photo,
        commands,
    );

    if snapshot.launch.is_none() {
        state.launch_focus_stage = None;
    }

    let showing_overlay_card = snapshot.launch.is_some()
        || snapshot.mod_profile_preview.is_some()
        || snapshot.game_settings.is_some()
        || state.build_queue_open
        || state.controls_open;

    if showing_overlay_card {
        let body = Rect::from_min_max(
            Pos2::new(screen.left(), top.bottom()),
            screen.max,
        )
        .shrink2(Vec2::new(pad_x, 12.0));
        let mut body_ui = child_at(ui, body);
        let max_card_w = if state.controls_open {
            1220.0
        } else {
            OVERLAY_CARD_MAX_WIDTH
        };
        let overlay_w = (body.width() - if state.controls_open { 16.0 } else { 0.0 })
            .max(320.0)
            .min(max_card_w);
        let side_pad = ((body.width() - overlay_w) * 0.5).max(0.0);
        egui::ScrollArea::vertical()
            .id_salt("fn64-couch-home-overlay")
            .auto_shrink([false, false])
            .show(&mut body_ui, |ui| {
                ui.horizontal(|ui| {
                    if side_pad > 0.0 {
                        ui.add_space(side_pad);
                    }
                    ui.vertical(|ui| {
                        ui.set_width(overlay_w);
                        draw_notices(ui, snapshot.error.or(notice), snapshot.status);
                        if let Some(launch) = &snapshot.launch {
                            draw_launch(
                                ui,
                                launch,
                                &mut state.launch_focus_stage,
                                &mut state.focus,
                                commands,
                            );
                        } else if let Some(preview) = &snapshot.mod_profile_preview {
                            draw_mod_profile_preview(ui, preview, &mut state.focus, commands);
                        } else if let Some(settings) = &snapshot.game_settings {
                            state.sync_settings_buffers(settings);
                            draw_game_settings_panel(
                                ui,
                                settings,
                                &mut state.settings_title_buf,
                                &mut state.settings_genre_buf,
                                &mut state.cheat_input,
                                &mut state.game_settings_advanced_open,
                                &mut state.focus,
                                commands,
                            );
                        } else if state.controls_open {
                            draw_home_controls_inspector(ui, snapshot, state, commands);
                        } else if state.build_queue_open {
                            let queue = snapshot.build_queue.unwrap_or_default();
                            let mut queue_zone = FocusZone::new(FocusZoneId::HOME_BUILD_QUEUE);
                            let closed = draw_build_queue_card(
                                ui,
                                &queue,
                                compact,
                                true,
                                &mut queue_zone,
                                commands,
                            );
                            state.focus.register_zone(queue_zone);
                            if closed {
                                state.build_queue_open = false;
                            }
                        }
                    });
                });
            });
        state.focus.ensure_valid_focus();
        return outcome;
    }

    if let Some(homebrew) = snapshot.homebrew.as_ref().filter(|hb| hb.open) {
        let shelf_area = Rect::from_min_max(Pos2::new(screen.left(), top.bottom()), screen.max);
        super::free_games_modal::draw_shelf(
            ui,
            shelf_area,
            compact,
            pad_x,
            snapshot,
            homebrew,
            &mut state.free_games_modal,
            commands,
        );
        state.focus.ensure_valid_focus();
        return outcome;
    }

    match state.tab {
        HomeTab::Library => {
            let filter_top_gap = if compact { 7.0 } else { 10.0 };
            let filter_h = if compact {
                FILTER_ROW_COMPACT
            } else {
                FILTER_ROW_DESKTOP
            };
            let filter_rect = Rect::from_min_size(
                Pos2::new(screen.left(), top.bottom() + filter_top_gap),
                Vec2::new(screen.width(), filter_h),
            );
            let mut filter_zone = FocusZone::new(FocusZoneId::HOME_LIBRARY);
            let filter_changed = draw_filter_row(
                &mut child_at(ui, filter_rect),
                filter_rect,
                compact,
                pad_x,
                snapshot,
                state,
                &mut filter_zone,
            );
            let filter_focused_id = ui.ctx().memory(|m| m.focused());
            let filter_owns_focus = filter_focused_id.is_some_and(|fid| {
                filter_zone.controls().iter().any(|c| c.id == fid)
            }) || state
                .focus
                .active_control()
                .filter(|_| state.focus.show_focus_ring())
                .is_some_and(|cid| filter_zone.controls().iter().any(|c| c.id == cid));
            if filter_changed {
                visible = filtered_indices(
                    snapshot.games,
                    &state.search_query,
                    state.recent_only,
                    &state.filter,
                    state.sort,
                );
                resolve_selection(snapshot.games, &visible, state);
                ui.ctx().request_repaint();
            }

            let selected_game = visible
                .get(state.selected)
                .map(|&index| &snapshot.games[index]);
            let show_dock = selected_game.is_some();
            let dock_h = if show_dock {
                if compact {
                    DOCK_ZONE_COMPACT
                } else {
                    DOCK_ZONE_DESKTOP
                }
            } else {
                0.0
            };

            let grid_top = filter_rect.bottom();
            let grid_bottom = (screen.bottom() - dock_h).max(grid_top + 40.0);
            let grid_area = Rect::from_min_max(
                Pos2::new(screen.left(), grid_top),
                Pos2::new(screen.right(), grid_bottom),
            );

            let mut grid_ui = child_at(ui, grid_area);
            draw_library_grid(
                &mut grid_ui,
                grid_area,
                compact,
                pad_x,
                snapshot,
                &visible,
                state,
                hovering_file,
                notice,
                &mut filter_zone,
                commands,
            );

            if show_dock {
                // Soft vertical fade over the bottom edge of the scrolling cover grid.
                let fade_h = if compact { 30.0 } else { 24.0 };
                let fade_rect = Rect::from_min_max(
                    Pos2::new(screen.left(), (grid_bottom - fade_h).max(grid_top)),
                    Pos2::new(screen.right(), grid_bottom),
                );
                super::cover::paint_gradient_quad(
                    ui.painter(),
                    fade_rect,
                    0.0,
                    Color32::TRANSPARENT,
                    Color32::TRANSPARENT,
                    HOME_BG,
                    HOME_BG,
                );

                let dock_rect = Rect::from_min_max(
                    Pos2::new(screen.left(), grid_bottom),
                    screen.max,
                );
                if let Some(game) = selected_game {
                    draw_launch_dock(
                        &mut child_at(ui, dock_rect),
                        dock_rect,
                        compact,
                        pad_x,
                        snapshot,
                        game,
                        state,
                        filter_owns_focus,
                        &mut filter_zone,
                        commands,
                    );
                }
            }
            state.focus.register_zone(filter_zone);
        }
        HomeTab::Multiplayer => {
            let mut body = Rect::from_min_max(
                Pos2::new(screen.left(), top.bottom()),
                screen.max,
            )
            .shrink2(Vec2::new(pad_x, if compact { 8.0 } else { 14.0 }));
            let max_w = 1216.0;
            let inset = ((body.width() - max_w) * 0.5).max(0.0);
            body = body.shrink2(Vec2::new(inset, 0.0));
            let mut body_ui = child_at(ui, body);
            egui::ScrollArea::vertical()
                .id_salt("fn64-couch-online")
                .auto_shrink([false, false])
                .show(&mut body_ui, |ui| {
                    draw_notices(ui, snapshot.error.or(notice), snapshot.status);
                    outcome.ptt_held = draw_multiplayer(ui, snapshot, state, compact, commands);
                });
        }
        HomeTab::Settings => {
            let mut body = Rect::from_min_max(
                Pos2::new(screen.left(), top.bottom()),
                screen.max,
            )
            .shrink2(Vec2::new(pad_x, if compact { 10.0 } else { 18.0 }));
            let inset = ((body.width() - 1080.0) * 0.5).max(0.0);
            body = body.shrink2(Vec2::new(inset, 0.0));
            let mut body_ui = child_at(ui, body);
            egui::ScrollArea::vertical()
                .id_salt("fn64-couch-settings")
                .auto_shrink([false, false])
                .show(&mut body_ui, |ui| {
                    draw_notices(ui, snapshot.error.or(notice), snapshot.status);
                    draw_settings_tab(ui, snapshot, compact, scale_mode, state, commands);
                });
        }
        HomeTab::AddRom => {
            let body = Rect::from_min_max(
                Pos2::new(screen.left(), top.bottom()),
                screen.max,
            )
            .shrink2(Vec2::new(pad_x, 16.0));
            let mut body_ui = child_at(ui, body);
            draw_notices(&mut body_ui, snapshot.error.or(notice), snapshot.status);
            let width = body_ui.available_width();
            let height = (body_ui.available_height() - 4.0).max(180.0);
            draw_drop_prompt(&mut body_ui, Vec2::new(width, height), hovering_file, commands);
        }
    }

    state.focus.ensure_valid_focus();
    outcome
}

fn draw_notices(ui: &mut Ui, error: Option<&str>, status: Option<&str>) {
    if let Some(error) = error {
        ui.label(RichText::new(error).font(ui_medium(13.0)).color(ALERT));
        ui.add_space(4.0);
    }
    if let Some(status) = status {
        ui.label(
            RichText::new(status)
                .font(ui_regular(12.5))
                .color(TEXT_MUTED),
        );
        ui.add_space(4.0);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_top_bar(
    ui: &mut Ui,
    rect: Rect,
    compact: bool,
    pad_x: f32,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    active_profile: Option<&UserProfile>,
    active_photo: Option<egui::TextureId>,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut open_profile_picker = false;
    let mut top_zone = FocusZone::new(FocusZoneId::HOME_TOP_BAR);

    ui.painter()
        .rect_filled(rect, CornerRadius::ZERO, TOPBAR_BG);
    ui.painter().line_segment(
        [
            Pos2::new(rect.left(), rect.bottom() - 0.5),
            Pos2::new(rect.right(), rect.bottom() - 0.5),
        ],
        Stroke::new(1.0, HAIRLINE),
    );

    // 1. Left brand mark (`[64] fn64`)
    let glyph_side = if compact { 20.0 } else { 24.0 };
    let glyph_rect = Rect::from_center_size(
        Pos2::new(rect.left() + pad_x + glyph_side * 0.5, rect.center().y),
        Vec2::splat(glyph_side),
    );
    ui.painter().rect_filled(
        glyph_rect,
        CornerRadius::same(if compact { 5 } else { 6 }),
        CTA_BG,
    );
    ui.painter().text(
        glyph_rect.center(),
        Align2::CENTER_CENTER,
        "64",
        mono_semibold(if compact { 9.5 } else { 11.0 }),
        CTA_FG,
    );
    ui.painter().text(
        Pos2::new(
            glyph_rect.right() + if compact { 8.0 } else { 10.0 },
            rect.center().y,
        ),
        Align2::LEFT_CENTER,
        "fn64",
        display_font(if compact { 14.5 } else { 17.0 }),
        TEXT,
    );

    // 2. Center navigation tabs (`Library`, `Free Games`, `Online`, `Settings`)
    let free_games_open = snapshot.homebrew.is_some_and(|hb| hb.open);
    let tab_font_size = if compact { 12.0 } else { 14.0 };
    let tab_gap = if compact { 20.0 } else { 28.0 };
    let tabs = [
        ("Library", state.tab == HomeTab::Library && !free_games_open),
        ("Free Games", free_games_open),
        ("Online", state.tab == HomeTab::Multiplayer && !free_games_open),
        ("Settings", state.tab == HomeTab::Settings && !free_games_open),
    ];

    let tab_widths: Vec<f32> = tabs
        .iter()
        .map(|(label, active)| {
            let font = if *active {
                ui_semibold(tab_font_size)
            } else {
                ui_medium(tab_font_size)
            };
            ui.painter()
                .layout_no_wrap((*label).to_owned(), font, TEXT)
                .size()
                .x
        })
        .collect();
    let total_tabs_w: f32 =
        tab_widths.iter().sum::<f32>() + tab_gap * (tabs.len().saturating_sub(1) as f32);
    let mut tab_x = (rect.center().x - total_tabs_w * 0.5).max(glyph_rect.right() + 68.0);
    let nav_enabled = snapshot.launch.is_none();

    for ((label, active), width) in tabs.into_iter().zip(tab_widths) {
        let tab_rect = Rect::from_min_size(Pos2::new(tab_x, rect.top()), Vec2::new(width, rect.height()));
        let sense = if nav_enabled {
            Sense::CLICK | Sense::FOCUSABLE
        } else {
            Sense::hover()
        };
        let resp = ui.interact(tab_rect, ui.make_persistent_id(("top-tab", label)), sense);
        top_zone.register_enabled_with_rect(resp.id, nav_enabled, tab_rect);

        let text_color = if active {
            TEXT
        } else if nav_enabled && resp.hovered() {
            Color32::from_rgb(0xCE, 0xD4, 0xE2)
        } else {
            Color32::from_rgb(0x84, 0x8D, 0xA0)
        };
        let font = if active {
            ui_semibold(tab_font_size)
        } else {
            ui_medium(tab_font_size)
        };
        ui.painter()
            .text(tab_rect.center(), Align2::CENTER_CENTER, label, font, text_color);

        if label == "Online" && snapshot.room.is_some() {
            ui.painter().circle_filled(
                Pos2::new(tab_rect.left() - 9.0, tab_rect.center().y),
                3.2,
                READY,
            );
        }

        if active {
            let underline = Rect::from_min_max(
                Pos2::new(tab_rect.left(), rect.bottom() - 2.0),
                Pos2::new(tab_rect.right(), rect.bottom()),
            );
            ui.painter()
                .rect_filled(underline, CornerRadius::same(1), CTA_BG);
        }
        if resp.has_focus() {
            let ring_rect = Rect::from_center_size(
                tab_rect.center(),
                Vec2::new(tab_rect.width() + 16.0, (rect.height() - 14.0).max(26.0)),
            );
            ui.painter().rect_stroke(
                ring_rect,
                CornerRadius::same(8),
                Stroke::new(2.0, HOME_FOCUS_RING),
                StrokeKind::Outside,
            );
        }

        if nav_enabled && resp.clicked() {
            state.options_open = false;
            state.build_queue_open = false;
            state.controls_open = false;
            match label {
                "Library" => {
                    if free_games_open {
                        commands.push(CouchCommand::CloseFreeGames);
                    }
                    state.tab = HomeTab::Library;
                }
                "Free Games" => {
                    if !free_games_open {
                        commands.push(CouchCommand::OpenFreeGames);
                    }
                }
                "Online" => {
                    if free_games_open {
                        commands.push(CouchCommand::CloseFreeGames);
                    }
                    state.tab = HomeTab::Multiplayer;
                }
                "Settings" => {
                    if free_games_open {
                        commands.push(CouchCommand::CloseFreeGames);
                    }
                    state.tab = HomeTab::Settings;
                }
                _ => {}
            }
        }
        tab_x += width + tab_gap;
    }

    // 3. Right utility cluster: Search + Add ROM + Profile avatar chip
    let right_rect = Rect::from_min_max(
        Pos2::new(tab_x.max(rect.center().x + total_tabs_w * 0.5 + 12.0), rect.top()),
        Pos2::new(rect.right() - pad_x, rect.bottom()),
    );
    if right_rect.width() > 36.0 && snapshot.launch.is_none() {
        let mut right_ui = child_at(ui, right_rect);
        right_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let btn_h = 32.0;
            let btn_radius = if compact { 6 } else { 8 };
            ui.spacing_mut().item_spacing.x = if compact { 7.0 } else { 10.0 };

            // Circular Profile chip
            let avatar_resp =
                draw_compact_avatar_chip(ui, active_profile, active_photo, btn_h, &mut top_zone);
            if active_profile.is_some() && avatar_resp.clicked() {
                open_profile_picker = true;
            }

            // `+ Add ROM` button (full pill on Desktop, `+` icon button on Couch TV 1.5x)
            let add_resp = if compact {
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(btn_h), Sense::click());
                paint_topbar_button_bg(ui, r, btn_radius, resp.hovered(), false);
                paint_icon(
                    ui.painter(),
                    Rect::from_center_size(r.center(), Vec2::splat(13.0)),
                    Icon::Plus,
                    if resp.hovered() { TEXT } else { TEXT_SECONDARY },
                );
                paint_focus_ring(ui, &resp);
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Add ROM")
                });
                resp.on_hover_text("Add ROM or Folder")
            } else {
                let galley = ui.painter().layout_no_wrap(
                    "Add ROM".to_owned(),
                    ui_medium(12.5),
                    Color32::from_rgb(0xDC, 0xE1, 0xEC),
                );
                let total_w = 12.0 + 13.0 + 6.0 + galley.size().x + 12.0;
                let (r, resp) = ui.allocate_exact_size(Vec2::new(total_w, btn_h), Sense::click());
                paint_topbar_button_bg(ui, r, btn_radius, resp.hovered(), true);
                let icon_rect = Rect::from_center_size(
                    Pos2::new(r.left() + 12.0 + 6.5, r.center().y),
                    Vec2::splat(13.0),
                );
                let fg = if resp.hovered() {
                    TEXT
                } else {
                    Color32::from_rgb(0xDC, 0xE1, 0xEC)
                };
                paint_icon(ui.painter(), icon_rect, Icon::Plus, fg);
                ui.painter().galley(
                    Pos2::new(icon_rect.right() + 6.0, r.center().y - galley.size().y * 0.5),
                    galley,
                    fg,
                );
                paint_focus_ring(ui, &resp);
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Add ROM")
                });
                resp
            };
            top_zone.register_with_rect(add_resp.id, add_resp.rect);
            egui::Popup::menu(&add_resp).show(|ui| {
                ui.set_min_width(176.0);
                ui.spacing_mut().item_spacing.y = 4.0;
                if ui.button("Open ROM File...").clicked() {
                    commands.push(CouchCommand::OpenRomDialog);
                    ui.close();
                }
                if ui.button("Add ROM Folder...").clicked() {
                    commands.push(CouchCommand::AddLibraryFolder);
                    ui.close();
                }
                if ui.button("Drop ROMs or Folder").clicked() {
                    state.tab = HomeTab::AddRom;
                    ui.close();
                }
            });

            // Quiet Search trigger (expands cleanly inline when clicked or active)
            let search_active = state.search_open || !state.search_query.is_empty();
            let (s_rect, s_resp) = ui.allocate_exact_size(Vec2::splat(btn_h), Sense::click());
            paint_topbar_button_bg(ui, s_rect, btn_radius, s_resp.hovered() || search_active, false);
            paint_icon(
                ui.painter(),
                Rect::from_center_size(s_rect.center(), Vec2::splat(if compact { 12.5 } else { 14.5 })),
                Icon::Search,
                if s_resp.hovered() || search_active {
                    TEXT
                } else {
                    TEXT_SECONDARY
                },
            );
            paint_focus_ring(ui, &s_resp);
            top_zone.register_with_rect(s_resp.id, s_resp.rect);
            if s_resp.on_hover_text("Search library (/)").clicked() {
                if state.search_open && state.search_query.is_empty() {
                    state.search_open = false;
                } else {
                    state.tab = HomeTab::Library;
                    state.search_open = true;
                    state.focus_search_next_frame = true;
                }
            }

            if search_active && ui.available_width() > 96.0 {
                let field_w = (ui.available_width() - 6.0).min(if compact { 120.0 } else { 175.0 });
                let field = ui.add(
                    egui::TextEdit::singleline(&mut state.search_query)
                        .hint_text("Search library...")
                        .margin(egui::Margin::symmetric(9, if compact { 4 } else { 6 }))
                        .desired_width(field_w)
                        .char_limit(SEARCH_CHAR_LIMIT),
                );
                top_zone.register_text_edit_with_rect(field.id, true, field.rect);
                if std::mem::take(&mut state.focus_search_next_frame) {
                    field.request_focus();
                }
                if field.changed() {
                    state.tab = HomeTab::Library;
                }
                if field.lost_focus() && state.search_query.is_empty() {
                    state.search_open = false;
                }
            }
        });
    }

    let focused_id = ui.ctx().memory(|m| m.focused());
    let egui_top_focus = focused_id.is_some_and(|fid| {
        top_zone.controls().iter().any(|c| c.id == fid)
    });
    let mirrored_top_focus = state
        .focus
        .active_control()
        .filter(|_| state.focus.show_focus_ring())
        .is_some_and(|cid| top_zone.controls().iter().any(|c| c.id == cid));
    state.top_bar_owns_focus = egui_top_focus || mirrored_top_focus;
    state.focus.register_zone(top_zone);
    open_profile_picker
}

fn paint_topbar_button_bg(ui: &Ui, rect: Rect, radius: u8, highlighted: bool, emphasized: bool) {
    let fill = if highlighted {
        Color32::from_rgb(0x1C, 0x21, 0x2F)
    } else if emphasized {
        Color32::from_rgba_unmultiplied(255, 255, 255, 12)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 9)
    };
    let border = if highlighted {
        Color32::from_rgba_unmultiplied(255, 255, 255, 48)
    } else if emphasized {
        Color32::from_rgba_unmultiplied(255, 255, 255, 34)
    } else {
        HAIRLINE
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(radius),
        fill,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
}

fn draw_filter_row(
    ui: &mut Ui,
    rect: Rect,
    compact: bool,
    pad_x: f32,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    zone: &mut FocusZone,
) -> bool {
    let mut changed = false;
    let inner = rect.shrink2(Vec2::new(pad_x, 0.0));
    let mut row_ui = child_at(ui, inner);

    row_ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = if compact { 5.0 } else { 7.0 };

        let all_active = state.filter == LibraryFilter::All && !state.recent_only;
        let all_resp = library_filter_pill(ui, "All", all_active, compact);
        zone.register_with_rect(all_resp.id, all_resp.rect);
        if all_resp.clicked() && !all_active {
            state.filter = LibraryFilter::All;
            state.recent_only = false;
            state.options_open = false;
            changed = true;
        }

        let fav_active = state.filter == LibraryFilter::Favorites;
        let fav_resp = library_filter_pill(ui, "Favorites", fav_active, compact);
        zone.register_with_rect(fav_resp.id, fav_resp.rect);
        if fav_resp.clicked() && !fav_active {
            state.filter = LibraryFilter::Favorites;
            state.recent_only = false;
            state.options_open = false;
            changed = true;
        }

        let queue_pill_label = snapshot
            .build_queue
            .filter(|q| q.has_items())
            .map(|q| q.pill_label());
        let queue_pill_reserve = queue_pill_label.as_ref().map_or(0.0, |label| {
            let font = ui_medium(if compact { 11.5 } else { 12.5 });
            let w = ui
                .painter()
                .layout_no_wrap(label.clone(), font, TEXT)
                .size()
                .x;
            w + if compact { 44.0 } else { 52.0 }
        });

        let genres = state.available_genres.clone();
        // Reserve space for the right-aligned Sort dropdown + Build Queue pill (plus RB hint).
        let reserve_right = (if compact { 126.0 } else { 160.0 }) + queue_pill_reserve;
        for genre in genres {
            if ui.available_width() < reserve_right + 56.0 {
                break;
            }
            let active = matches!(&state.filter, LibraryFilter::Genre(g) if g.eq_ignore_ascii_case(&genre));
            let resp = library_filter_pill(ui, &genre, active, compact);
            zone.register_with_rect(resp.id, resp.rect);
            if resp.clicked() && !active {
                state.filter = LibraryFilter::Genre(genre);
                state.recent_only = false;
                state.options_open = false;
                changed = true;
            }
        }

        if !state.search_query.trim().is_empty() && ui.available_width() > reserve_right + 48.0 {
            let clear = library_filter_pill(ui, "Clear", false, compact);
            zone.register_with_rect(clear.id, clear.rect);
            if clear.clicked() {
                state.clear_filter();
                changed = true;
            }
        }

        // Right side: quiet `Sort: Recent v` dropdown and compact Build Queue pill when active/queued.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = if compact { 6.0 } else { 8.0 };
            let sort_resp = draw_sort_button(ui, state.sort, compact);
            zone.register_with_rect(sort_resp.id, sort_resp.rect);
            egui::Popup::menu(&sort_resp).show(|ui| {
                ui.set_min_width(128.0);
                ui.spacing_mut().item_spacing.y = 3.0;
                for option in LibrarySort::ALL {
                    let selected = state.sort == option;
                    if ui.selectable_label(selected, option.label()).clicked() && !selected {
                        state.sort = option;
                        changed = true;
                        ui.close();
                    }
                }
            });

            if let Some(pill_label) = &queue_pill_label {
                let pill_resp = build_queue_header_pill(ui, pill_label, compact);
                zone.register_with_rect(pill_resp.id, pill_resp.rect);
                if pill_resp.clicked() {
                    state.options_open = false;
                    state.build_queue_open = true;
                }
            }
        });
    });

    changed
}

fn library_filter_pill(ui: &mut Ui, label: &str, active: bool, compact: bool) -> egui::Response {
    let height = 32.0;
    let pad_x = if compact { 10.0 } else { 13.0 };
    let radius = 14;
    let font_size = if compact { 11.5 } else { 12.5 };
    let font = if active {
        ui_semibold(font_size)
    } else {
        ui_medium(font_size)
    };
    let text_color = if active {
        CTA_FG
    } else {
        Color32::from_rgb(0x93, 0x9C, 0xAE)
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, text_color);
    let size = Vec2::new(galley.size().x + pad_x * 2.0, height);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());

    let (fill, stroke, fg) = if active {
        (CTA_BG, Stroke::new(1.0, CTA_BG), CTA_FG)
    } else if response.hovered() {
        (
            Color32::from_rgb(0x1C, 0x21, 0x2F),
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 34)),
            TEXT,
        )
    } else {
        (
            Color32::from_rgba_unmultiplied(255, 255, 255, 7),
            Stroke::new(1.0, HAIRLINE),
            text_color,
        )
    };
    ui.painter()
        .rect(rect, CornerRadius::same(radius), fill, stroke, StrokeKind::Inside);
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    ui.painter().galley(pos.min, galley, fg);
    paint_focus_ring(ui, &response);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    response
}

fn build_queue_header_pill(ui: &mut Ui, label: &str, compact: bool) -> egui::Response {
    let height = 32.0;
    let pad_x = if compact { 10.0 } else { 12.0 };
    let dot_d = 7.0;
    let dot_gap = 6.0;
    let radius = 14;
    let font_size = if compact { 11.5 } else { 12.5 };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), ui_semibold(font_size), TEXT);
    let size = Vec2::new(pad_x + dot_d + dot_gap + galley.size().x + pad_x, height);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());

    let fill = if response.hovered() {
        Color32::from_rgb(0x23, 0x26, 0x33)
    } else {
        Color32::from_rgb(0x18, 0x1B, 0x26)
    };
    let stroke = if response.hovered() {
        Stroke::new(1.0, BUILDING)
    } else {
        Stroke::new(
            1.0,
            Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 120),
        )
    };
    ui.painter()
        .rect(rect, CornerRadius::same(radius), fill, stroke, StrokeKind::Inside);
    let dot_center = Pos2::new(rect.left() + pad_x + dot_d * 0.5, rect.center().y);
    ui.painter().circle_filled(dot_center, dot_d * 0.5, BUILDING);
    let text_pos = Pos2::new(
        rect.left() + pad_x + dot_d + dot_gap,
        rect.center().y - galley.size().y * 0.5,
    );
    ui.painter().galley(text_pos, galley, TEXT);
    if response.gained_focus()
        || (response.has_focus() && !ui.clip_rect().contains_rect(response.rect))
    {
        response.scroll_to_me(Some(egui::Align::Center));
    }
    paint_focus_ring_with_radius(ui, &response, radius);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    response
}

fn draw_sort_button(ui: &mut Ui, sort: LibrarySort, compact: bool) -> egui::Response {
    let height = 32.0;
    let radius = 7;
    let font_size = if compact { 11.5 } else { 12.5 };
    let pad_x = if compact { 9.0 } else { 11.0 };

    let prefix_color = Color32::from_rgb(0x72, 0x7B, 0x8E);
    let value_color = Color32::from_rgb(0xD7, 0xDC, 0xE8);
    let prefix = ui
        .painter()
        .layout_no_wrap("Sort:".to_owned(), ui_regular(font_size), prefix_color);
    let value = ui
        .painter()
        .layout_no_wrap(sort.label().to_owned(), ui_medium(font_size), value_color);
    let chevron_w = if compact { 9.0 } else { 10.0 };
    let gap = if compact { 4.0 } else { 6.0 };
    let total_w = pad_x + prefix.size().x + gap + value.size().x + gap + chevron_w + pad_x;

    let (rect, response) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::click());
    let fill = if response.hovered() {
        Color32::from_rgb(0x1C, 0x21, 0x2F)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 7)
    };
    let stroke = if response.hovered() {
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 34))
    } else {
        Stroke::new(1.0, HAIRLINE)
    };
    ui.painter()
        .rect(rect, CornerRadius::same(radius), fill, stroke, StrokeKind::Inside);

    let mut x = rect.left() + pad_x;
    ui.painter().galley(
        Pos2::new(x, rect.center().y - prefix.size().y * 0.5),
        prefix.clone(),
        prefix_color,
    );
    x += prefix.size().x + gap;
    ui.painter().galley(
        Pos2::new(x, rect.center().y - value.size().y * 0.5),
        value.clone(),
        value_color,
    );
    x += value.size().x + gap;
    let chev_rect = Rect::from_center_size(
        Pos2::new(x + chevron_w * 0.5, rect.center().y),
        Vec2::splat(chevron_w),
    );
    paint_icon(ui.painter(), chev_rect, Icon::ChevronDown, prefix_color);
    paint_focus_ring(ui, &response);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            format!("Sort: {}", sort.label()),
        )
    });
    response
}

#[allow(clippy::too_many_arguments)]
fn draw_library_grid(
    ui: &mut Ui,
    area: Rect,
    compact: bool,
    pad_x: f32,
    snapshot: &CouchHomeSnapshot<'_>,
    visible: &[usize],
    state: &mut HomeState,
    hovering_file: bool,
    notice: Option<&str>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let top_pad = if compact { 12.0 } else { 16.0 };
    let ring_pad = 4.0;
    let columns = grid_columns_for_width(area.width());
    state.last_grid_columns = columns;

    let col_gap = if compact {
        18.0
    } else if columns >= 4 {
        24.0
    } else {
        18.0
    };
    let row_gap = if compact { 16.0 } else { 22.0 };
    let cover_radius = if compact { 8 } else { 10 };

    egui::ScrollArea::vertical()
        .id_salt("fn64-cinema-cover-grid")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let content_w = (ui.available_width() - pad_x * 2.0).max(160.0);
            ui.add_space(top_pad);

            if let Some(error) = snapshot.error.or(notice) {
                ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    ui.label(RichText::new(error).font(ui_medium(12.5)).color(ALERT));
                });
                ui.add_space(8.0);
            }

            if hovering_file && !snapshot.games.is_empty() {
                ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    ui.label(
                        RichText::new("Release to add")
                            .font(ui_semibold(13.0))
                            .color(HOME_FOCUS_RING),
                    );
                });
                ui.add_space(8.0);
            }

            if snapshot.games.is_empty() {
                ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    let h = (area.height() - 48.0).max(200.0);
                    draw_drop_prompt(ui, Vec2::new(content_w, h), hovering_file, commands);
                });
                return;
            }

            if visible.is_empty() {
                let message = if state.filter == LibraryFilter::Favorites
                    && state.search_query.trim().is_empty()
                {
                    "No favorite games yet."
                } else if let LibraryFilter::Genre(g) = &state.filter {
                    if state.search_query.trim().is_empty() {
                        "No games in this genre match."
                    } else {
                        let _ = g;
                        "No matching games."
                    }
                } else {
                    "No matching games."
                };
                ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    ui.label(
                        RichText::new(message)
                            .font(ui_regular(13.5))
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(10.0);
                    let show_all = secondary_button(ui, "Show All");
                    zone.register_with_rect(show_all.id, show_all.rect);
                    if show_all.clicked() {
                        state.clear_filter();
                        ui.ctx().request_repaint();
                    }
                });
                return;
            }

            let card_w = ((content_w - col_gap * (columns - 1) as f32)
                / columns as f32)
                .max(80.0);
            let card_h = (card_w * 0.7).round();
            let card_size = Vec2::new(card_w, card_h);
            let title_gap = if compact { 7.0 } else { 9.0 };
            let title_size = if compact { 12.0 } else { 13.5 };
            let reveal = std::mem::take(&mut state.reveal_selected);
            let mut selected_cover_rect: Option<Rect> = None;

            ui.add_space(ring_pad);
            for (row_idx, chunk) in visible.chunks(columns).enumerate() {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_space(pad_x);
                    ui.spacing_mut().item_spacing.x = col_gap;
                    for (offset, &raw_index) in chunk.iter().enumerate() {
                        let vis_index = row_idx * columns + offset;
                        let game = &snapshot.games[raw_index];
                        let is_selected = vis_index == state.selected;

                        ui.vertical(|ui| {
                            ui.set_width(card_w);
                            ui.spacing_mut().item_spacing.y = 0.0;

                            let (rect, response) = ui.allocate_exact_size(card_size, Sense::CLICK);
                            zone.register_with_rect(response.id, rect);

                            let border = if is_selected {
                                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 56))
                            } else if response.hovered() {
                                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 72))
                            } else {
                                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 23))
                            };

                            paint_game_cover_rounded(
                                ui.ctx(),
                                ui.painter(),
                                rect,
                                &mut state.cover_cache,
                                game.id,
                                game.custom_cover,
                                game.content_hash,
                                "",
                                cover_radius,
                                border,
                            );

                            if is_selected {
                                selected_cover_rect = Some(rect.expand(2.0));
                            }
                            if is_selected && reveal {
                                ui.scroll_to_rect(rect.expand(8.0), None);
                            }
                            if response.clicked() {
                                state.selected = vis_index;
                                let id = game.id.to_owned();
                                state.preferred_id = Some(id.clone());
                                state.active_id = Some(id);
                                state.options_open = false;
                            }
                            if response.double_clicked() && game.available {
                                commands.push(CouchCommand::Play {
                                    id: game.id.to_owned(),
                                });
                            }

                            ui.add_space(title_gap);
                            let title_color = if is_selected {
                                TEXT
                            } else {
                                Color32::from_rgb(0xB4, 0xBC, 0xCB)
                            };
                            let title_font = if is_selected {
                                ui_semibold(title_size)
                            } else {
                                ui_medium(title_size)
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(game.title)
                                        .font(title_font)
                                        .color(title_color),
                                )
                                .truncate(),
                            );
                        });
                    }
                });
                ui.add_space(row_gap);
            }

            if let Some(target_rect) = selected_cover_rect {
                let animated = state.animate_focus_ring(ui.ctx(), target_rect);
                if !state.top_bar_owns_focus {
                    ui.painter().rect_stroke(
                        animated,
                        CornerRadius::same(cover_radius + 2),
                        Stroke::new(2.0, HOME_FOCUS_RING),
                        StrokeKind::Outside,
                    );
                }
            }
            ui.add_space(12.0);
        });
}

#[allow(clippy::too_many_arguments)]
fn draw_launch_dock(
    ui: &mut Ui,
    rect: Rect,
    compact: bool,
    pad_x: f32,
    snapshot: &CouchHomeSnapshot<'_>,
    game: &CouchGame<'_>,
    state: &mut HomeState,
    filter_owns_focus: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    ui.painter()
        .rect_filled(rect, CornerRadius::ZERO, HOME_BG);
    if compact {
        ui.painter().line_segment(
            [
                Pos2::new(rect.left(), rect.top() + 0.5),
                Pos2::new(rect.right(), rect.top() + 0.5),
            ],
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
        );
    }

    let dock_h = if compact { 48.0 } else { 62.0 };
    let dock_w = if compact {
        (rect.width() - pad_x * 2.0).max(280.0)
    } else {
        (rect.width() - pad_x * 2.0).clamp(480.0, 740.0)
    };
    let dock_top = rect.top() + if compact { 6.0 } else { 4.0 };
    let dock_rect = Rect::from_min_size(
        Pos2::new(rect.center().x - dock_w * 0.5, dock_top),
        Vec2::new(dock_w, dock_h),
    );
    let dock_radius = if compact { 10 } else { 14 };
    ui.painter().rect(
        dock_rect,
        CornerRadius::same(dock_radius),
        DOCK_BG,
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 33)),
        StrokeKind::Inside,
    );

    let engine_pill = EngineStatusPill::for_home(
        game.native,
        game.native_elapsed,
        snapshot.engine_unavailable_note,
    );
    if game.native.in_progress() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(1));
    }

    // Reserve right side for buttons, left side for thumbnail + title + metadata.
    let pad_l = if compact { 8.0 } else { 11.0 };
    let pad_r = if compact { 9.0 } else { 12.0 };
    let btn_h = if compact { 34.0 } else { 38.0 };
    let btn_radius = if compact { 7 } else { 9 };
    let btn_gap = if compact { 6.0 } else { 8.0 };

    let inner = Rect::from_min_max(
        Pos2::new(dock_rect.left() + pad_l, dock_rect.top()),
        Pos2::new(dock_rect.right() - pad_r, dock_rect.bottom()),
    );

    let mut options_anchor = Rect::NOTHING;
    let mut actions_left_x = inner.right();
    let mut dock_owns_focus = false;

    // Right actions cluster (measured right-to-left)
    let mut right_ui = child_at(ui, inner);
    right_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = btn_gap;

        let opt_resp = dock_secondary_button(ui, "Options", btn_h, btn_radius, compact);
        dock_owns_focus |= opt_resp.has_focus();
        zone.register_with_rect(opt_resp.id, opt_resp.rect);
        options_anchor = opt_resp.rect;
        if opt_resp.clicked() {
            state.options_open = !state.options_open;
            if state.options_open {
                state.options_edit_game_id = None;
            }
        }
        actions_left_x = actions_left_x.min(opt_resp.rect.left());

        let saves_resp = dock_secondary_button(ui, "Saves", btn_h, btn_radius, compact);
        dock_owns_focus |= saves_resp.has_focus();
        zone.register_with_rect(saves_resp.id, saves_resp.rect);
        if saves_resp.clicked() {
            state.options_open = false;
            commands.push(CouchCommand::ManageSaves {
                id: game.id.to_owned(),
            });
        }
        actions_left_x = actions_left_x.min(saves_resp.rect.left());

        let play_resp = if game.available {
            dock_play_button(ui, "Play", btn_h, btn_radius, compact)
        } else {
            dock_play_button(ui, "Locate ROM...", btn_h, btn_radius, compact)
        };
        dock_owns_focus |= play_resp.has_focus();
        zone.register_with_rect(play_resp.id, play_resp.rect);
        if play_resp.clicked() {
            state.options_open = false;
            if game.available {
                commands.push(CouchCommand::Play {
                    id: game.id.to_owned(),
                });
            } else {
                commands.push(CouchCommand::RepairMissingRom {
                    id: game.id.to_owned(),
                });
            }
        }
        actions_left_x = actions_left_x.min(play_resp.rect.left());
    });

    // Left cluster: mini cover thumb + focused title + live engine & genre metadata
    let thumb_size = if compact {
        Vec2::new(40.0, 28.0)
    } else {
        Vec2::new(56.0, 40.0)
    };
    let thumb_radius = if compact { 4 } else { 6 };
    let thumb_rect = Rect::from_center_size(
        Pos2::new(inner.left() + thumb_size.x * 0.5, inner.center().y),
        thumb_size,
    );
    paint_game_cover_rounded(
        ui.ctx(),
        ui.painter(),
        thumb_rect,
        &mut state.cover_cache,
        game.id,
        game.custom_cover,
        game.content_hash,
        "",
        thumb_radius,
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 30)),
    );

    let text_left = thumb_rect.right() + if compact { 10.0 } else { 13.0 };
    let text_right = (actions_left_x - 12.0).max(text_left + 40.0);
    let text_rect = Rect::from_min_max(
        Pos2::new(text_left, dock_rect.top() + if compact { 5.0 } else { 10.0 }),
        Pos2::new(text_right, dock_rect.bottom() - if compact { 4.0 } else { 8.0 }),
    );
    let mut text_ui = child_at(ui, text_rect);
    text_ui.spacing_mut().item_spacing.y = if compact { 1.5 } else { 3.0 };
    text_ui.add(
        egui::Label::new(
            RichText::new(game.title)
                .font(display_font(if compact { 13.0 } else { 15.5 }))
                .color(TEXT),
        )
        .truncate(),
    );

    // Live metadata row: engine status dot + label + optional genre + optional disambiguator/copies
    let meta_font_size = if compact { 10.5 } else { 12.0 };
    let dot_color = if !game.available {
        BUILDING
    } else {
        match engine_pill.tone {
            EnginePillTone::Native => READY,
            EnginePillTone::Building => BUILDING,
            EnginePillTone::Failed => ALERT,
            EnginePillTone::InstantPlay => TEXT_MUTED,
        }
    };
    let runtime_label = if !game.available {
        "Game file not found"
    } else {
        engine_pill.label.as_str()
    };
    let runtime_color = if !game.available {
        BUILDING
    } else if engine_pill.tone == EnginePillTone::Failed {
        ALERT
    } else {
        Color32::from_rgb(0xD2, 0xDA, 0xE8)
    };

    let meta_resp = text_ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (dot_r, _) = ui.allocate_exact_size(Vec2::new(7.0, 13.0), Sense::hover());
            ui.painter().circle_filled(dot_r.center(), 3.2, dot_color);
            ui.add(
                egui::Label::new(
                    RichText::new(runtime_label)
                        .font(ui_medium(meta_font_size))
                        .color(runtime_color),
                )
                .truncate(),
            );
            if let Some(genre) = game.genre.map(str::trim).filter(|g| !g.is_empty()) {
                paint_meta_dot(ui);
                ui.add(
                    egui::Label::new(
                        RichText::new(genre)
                            .font(ui_regular(meta_font_size))
                            .color(TEXT_SECONDARY),
                    )
                    .truncate(),
                );
            }
            if !compact {
                if let Some(year) = game.year.filter(|&y| y > 0) {
                    paint_meta_dot(ui);
                    ui.label(
                        RichText::new(year.to_string())
                            .font(ui_regular(meta_font_size))
                            .color(TEXT_MUTED),
                    );
                }
            }
            if let Some(players) = game.players.map(str::trim).filter(|p| !p.is_empty()) {
                paint_meta_dot(ui);
                ui.add(
                    egui::Label::new(
                        RichText::new(players)
                            .font(ui_regular(meta_font_size))
                            .color(TEXT_MUTED),
                    )
                    .truncate(),
                );
            }
            if let Some(tag) = game.disambiguator {
                paint_meta_dot(ui);
                ui.add(
                    egui::Label::new(
                        RichText::new(tag)
                            .font(ui_regular(meta_font_size))
                            .color(TEXT_MUTED),
                    )
                    .truncate(),
                );
            }
            if game.duplicate_count > 0 {
                paint_meta_dot(ui);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{} copies", game.duplicate_count + 1))
                            .font(ui_regular(meta_font_size))
                            .color(TEXT_MUTED),
                    )
                    .truncate(),
                );
            }
        })
        .response;
    if let Some(detail) = engine_pill.detail.as_deref() {
        meta_resp.on_hover_text(detail);
    }

    // Focused game Options popover (rename title, edit genre, saves, cover, online, native build).
    // Rendered before the adaptive legend so same-frame popover open/close and
    // text-input focus transitions are reflected immediately in the legend.
    if state.options_open {
        draw_focused_game_options_popover(
            ui,
            options_anchor,
            snapshot,
            game,
            state,
            commands,
        );
    }

    // Input-adaptive legend directly below the floating dock.
    let chrome_owns_focus = state.top_bar_owns_focus || filter_owns_focus || dock_owns_focus;
    let editing_text =
        ui.ctx().text_edit_focused() || state.focus.trap_guard().is_editing();
    let legend_top = dock_rect.bottom() + if compact { 4.0 } else { 8.0 };
    let legend_bottom = (rect.bottom() - if compact { 3.0 } else { 8.0 }).max(legend_top + 25.0);
    let legend_rect = Rect::from_min_max(
        Pos2::new(rect.left() + pad_x, legend_top),
        Pos2::new(rect.right() - pad_x, legend_bottom),
    );
    draw_adaptive_legend(
        ui,
        legend_rect,
        snapshot.glyph_set,
        game.available,
        chrome_owns_focus,
        state.options_open,
        editing_text,
    );
}

fn paint_meta_dot(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(4.0, 12.0), Sense::hover());
    ui.painter()
        .circle_filled(r.center(), 1.5, Color32::from_rgb(0x55, 0x5E, 0x70));
}

fn dock_play_button(
    ui: &mut Ui,
    label: &str,
    height: f32,
    radius: u8,
    compact: bool,
) -> egui::Response {
    let font_size = if compact { 12.0 } else { 13.5 };
    let pad_x = if compact { 14.0 } else { 20.0 };
    let icon_size = if compact { 10.0 } else { 12.0 };
    let gap = if compact { 6.0 } else { 8.0 };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), ui_semibold(font_size), CTA_FG);
    let total_w = pad_x + icon_size + gap + galley.size().x + pad_x;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::click());
    let fill = if response.hovered() {
        Color32::WHITE
    } else {
        CTA_BG
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(radius), fill);
    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + pad_x + icon_size * 0.5, rect.center().y),
        Vec2::splat(icon_size),
    );
    paint_icon(ui.painter(), icon_rect, Icon::Play, CTA_FG);
    ui.painter().galley(
        Pos2::new(icon_rect.right() + gap, rect.center().y - galley.size().y * 0.5),
        galley,
        CTA_FG,
    );
    paint_focus_ring(ui, &response);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    response
}

fn dock_secondary_button(
    ui: &mut Ui,
    label: &str,
    height: f32,
    radius: u8,
    compact: bool,
) -> egui::Response {
    let font_size = if compact { 11.5 } else { 13.0 };
    let pad_x = if compact { 12.0 } else { 15.0 };
    let fg = Color32::from_rgb(0xDF, 0xE4, 0xEE);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), ui_medium(font_size), fg);
    let total_w = galley.size().x + pad_x * 2.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::click());
    let fill = if response.hovered() {
        Color32::from_rgb(0x24, 0x2B, 0x3C)
    } else {
        Color32::from_rgb(0x1C, 0x21, 0x2E)
    };
    let border = if response.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 52)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 28)
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(radius),
        fill,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    ui.painter()
        .galley(pos.min, galley, if response.hovered() { TEXT } else { fg });
    paint_focus_ring(ui, &response);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    response
}

fn draw_adaptive_legend(
    ui: &mut Ui,
    rect: Rect,
    glyph_set: InputGlyphSet,
    game_available: bool,
    chrome_owns_focus: bool,
    options_open: bool,
    editing_text: bool,
) {
    let label_font = ui_regular(14.0);
    let label_color = TEXT_MUTED;
    let cap_font = mono_medium(14.0);
    let gp_font = mono_semibold(14.0);
    // 25 pt badges keep N64 internal text >= 12 pt (25 * 0.48 = 12.0) while
    // all keycap/bumper labels use 14 pt mono matching legend typography.
    let badge_h = 25.0;

    enum Token<'a> {
        Keycap(&'a str),
        GamepadCircle(&'a str),
        PsShapeBadge(PsShape),
        N64Badge(N64Button),
        Bumper(&'a str),
        Text(&'a str),
        Dot,
    }

    // While a text input holds keyboard focus (Search or Options Display Title/Genre),
    // the first Esc/Back exits editing rather than closing the popover, and single-letter
    // shortcuts type text. While the Game Options popover is open (and not editing), it
    // owns activation and Back and swallows shelf shortcuts.
    let mut tokens: Vec<Token<'static>> = Vec::with_capacity(10);
    if editing_text {
        match glyph_set {
            InputGlyphSet::KeyboardMouse => {
                if options_open {
                    tokens.extend([
                        Token::Keycap("Enter"),
                        Token::Text("Save"),
                        Token::Dot,
                    ]);
                }
                tokens.extend([Token::Keycap("Esc"), Token::Text("Done Editing")]);
            }
            InputGlyphSet::StandardAbxy => {
                tokens.extend([Token::GamepadCircle("B"), Token::Text("Done Editing")]);
            }
            InputGlyphSet::ShapeButtons => {
                tokens.extend([
                    Token::PsShapeBadge(PsShape::Circle),
                    Token::Text("Done Editing"),
                ]);
            }
            InputGlyphSet::ClassicSixButton => {
                tokens.extend([
                    Token::N64Badge(N64Button::B),
                    Token::Text("Done Editing"),
                ]);
            }
        }
    } else if options_open {
        match glyph_set {
            InputGlyphSet::KeyboardMouse => {
                tokens.extend([
                    Token::Keycap("Enter"),
                    Token::Text("Select"),
                    Token::Dot,
                    Token::Keycap("Esc"),
                    Token::Text("Close"),
                ]);
            }
            InputGlyphSet::StandardAbxy => {
                tokens.extend([
                    Token::GamepadCircle("A"),
                    Token::Text("Select"),
                    Token::Dot,
                    Token::GamepadCircle("B"),
                    Token::Text("Close"),
                ]);
            }
            InputGlyphSet::ShapeButtons => {
                tokens.extend([
                    Token::PsShapeBadge(PsShape::Cross),
                    Token::Text("Select"),
                    Token::Dot,
                    Token::PsShapeBadge(PsShape::Circle),
                    Token::Text("Close"),
                ]);
            }
            InputGlyphSet::ClassicSixButton => {
                tokens.extend([
                    Token::N64Badge(N64Button::A),
                    Token::Text("Select"),
                    Token::Dot,
                    Token::N64Badge(N64Button::B),
                    Token::Text("Close"),
                ]);
            }
        }
    } else {
        // Only advertise "Play" when shelf activation will actually launch the game;
        // advertise "Select" when chrome/bar/dock owns focus; omit when shelf points
        // at an unavailable ROM (shelf activation is a no-op until Locate ROM is used).
        let primary_label: Option<&'static str> = if chrome_owns_focus {
            Some("Select")
        } else if game_available {
            Some("Play")
        } else {
            None
        };

        match glyph_set {
            InputGlyphSet::KeyboardMouse => {
                if let Some(primary) = primary_label {
                    tokens.push(Token::Keycap("Enter"));
                    tokens.push(Token::Text(primary));
                    tokens.push(Token::Dot);
                }
                tokens.extend([
                    Token::Keycap("S"),
                    Token::Text("Saves"),
                    Token::Dot,
                    Token::Keycap("O"),
                    Token::Text("Options"),
                ]);
            }
            InputGlyphSet::StandardAbxy => {
                if let Some(primary) = primary_label {
                    tokens.push(Token::GamepadCircle("A"));
                    tokens.push(Token::Text(primary));
                    tokens.push(Token::Dot);
                }
                tokens.extend([
                    Token::GamepadCircle("X"),
                    Token::Text("Options"),
                    Token::Dot,
                    Token::Bumper("LB"),
                    Token::Text("/"),
                    Token::Bumper("RB"),
                    Token::Text("Switch Tab"),
                ]);
            }
            InputGlyphSet::ShapeButtons => {
                if let Some(primary) = primary_label {
                    tokens.push(Token::PsShapeBadge(PsShape::Cross));
                    tokens.push(Token::Text(primary));
                    tokens.push(Token::Dot);
                }
                tokens.extend([
                    Token::PsShapeBadge(PsShape::Square),
                    Token::Text("Options"),
                    Token::Dot,
                    Token::Bumper("L1"),
                    Token::Text("/"),
                    Token::Bumper("R1"),
                    Token::Text("Switch Tab"),
                ]);
            }
            InputGlyphSet::ClassicSixButton => {
                if let Some(primary) = primary_label {
                    tokens.push(Token::N64Badge(N64Button::A));
                    tokens.push(Token::Text(primary));
                    tokens.push(Token::Dot);
                }
                tokens.extend([
                    Token::N64Badge(N64Button::CLeft),
                    Token::Text("Options"),
                    Token::Dot,
                    Token::Bumper("L"),
                    Token::Text("/"),
                    Token::Bumper("R"),
                    Token::Text("Switch Tab"),
                ]);
            }
        }
    }

    // Measure total width so the legend stays cleanly centered under the dock.
    let gap = 7.0;
    let widths: Vec<f32> = tokens
        .iter()
        .map(|tok| match tok {
            Token::Keycap(s) | Token::Bumper(s) => {
                ui.painter()
                    .layout_no_wrap((*s).to_owned(), cap_font.clone(), TEXT_SECONDARY)
                    .size()
                    .x
                    + 14.0
            }
            Token::GamepadCircle(s) => (ui
                .painter()
                .layout_no_wrap((*s).to_owned(), gp_font.clone(), CTA_FG)
                .size()
                .x
                + 12.0)
                .max(badge_h),
            Token::PsShapeBadge(_) | Token::N64Badge(_) => badge_h,
            Token::Text(s) => ui
                .painter()
                .layout_no_wrap((*s).to_owned(), label_font.clone(), label_color)
                .size()
                .x,
            Token::Dot => 10.0,
        })
        .collect();
    let total_w: f32 =
        widths.iter().sum::<f32>() + gap * (tokens.len().saturating_sub(1) as f32);
    let mut x = rect.center().x - total_w * 0.5;
    let cy = rect.center().y;

    for (tok, w) in tokens.into_iter().zip(widths) {
        match tok {
            Token::Keycap(s) => {
                let r = Rect::from_center_size(Pos2::new(x + w * 0.5, cy), Vec2::new(w, badge_h));
                ui.painter().rect(
                    r,
                    CornerRadius::same(5),
                    SURFACE_ELEVATED,
                    Stroke::new(1.0, HAIRLINE_STRONG),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    s,
                    cap_font.clone(),
                    TEXT_SECONDARY,
                );
            }
            Token::Bumper(s) => {
                let r = Rect::from_center_size(Pos2::new(x + w * 0.5, cy), Vec2::new(w, badge_h));
                ui.painter().rect(
                    r,
                    CornerRadius::same(6),
                    RAIL_CARD_BG,
                    Stroke::new(1.0, HAIRLINE_STRONG),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    s,
                    gp_font.clone(),
                    TEXT_SECONDARY,
                );
            }
            Token::GamepadCircle(s) => {
                let r = Rect::from_center_size(Pos2::new(x + w * 0.5, cy), Vec2::new(w, badge_h));
                ui.painter().rect_filled(
                    r,
                    CornerRadius::same((badge_h * 0.5) as u8),
                    CTA_BG,
                );
                ui.painter()
                    .text(r.center(), Align2::CENTER_CENTER, s, gp_font.clone(), CTA_FG);
            }
            Token::PsShapeBadge(shape) => {
                let center = Pos2::new(x + w * 0.5, cy);
                let color = match shape {
                    PsShape::Cross => PS_CROSS_BLUE,
                    PsShape::Square => PS_SQUARE_PINK,
                    PsShape::Circle => PS_CIRCLE_RED,
                    PsShape::Triangle => READY,
                };
                ui.painter().circle(
                    center,
                    badge_h * 0.5 - 0.5,
                    SURFACE_ELEVATED,
                    Stroke::new(1.2, color.gamma_multiply(0.8)),
                );
                paint_ps_shape(ui.painter(), center, 5.5, shape, color);
            }
            Token::N64Badge(button) => {
                let center = Pos2::new(x + w * 0.5, cy);
                paint_n64_button_badge(ui.painter(), center, badge_h, button);
            }
            Token::Text(s) => {
                ui.painter().text(
                    Pos2::new(x, cy),
                    Align2::LEFT_CENTER,
                    s,
                    label_font.clone(),
                    label_color,
                );
            }
            Token::Dot => {
                ui.painter()
                    .circle_filled(Pos2::new(x + w * 0.5, cy), 1.5, TEXT_MUTED);
            }
        }
        x += w + gap;
    }
}

fn draw_focused_game_options_popover(
    ui: &mut Ui,
    anchor: Rect,
    snapshot: &CouchHomeSnapshot<'_>,
    game: &CouchGame<'_>,
    state: &mut HomeState,
    commands: &mut Vec<CouchCommand>,
) {
    state.sync_options_buffers(game);
    let screen = ui.ctx().content_rect();
    let top_bar_h = if screen.width() < COMPACT_WIDTH_THRESHOLD {
        TOP_BAR_COMPACT
    } else {
        TOP_BAR_DESKTOP
    };
    let area_id = egui::Id::new("fn64-game-options-popover");
    let card_w = 356.0_f32.min(screen.width() - 32.0);
    let top_limit = screen.top() + top_bar_h + 6.0;
    let anchor_bottom = (anchor.top() - 8.0).clamp(top_limit + 160.0, screen.bottom() - 8.0);
    let anchor_right = anchor
        .right()
        .clamp(card_w + 16.0, (screen.right() - 16.0).max(card_w + 16.0));
    let max_scroll_h = (anchor_bottom - top_limit - 16.0).clamp(160.0, 580.0);
    let id = game.id.to_owned();

    let mut close_popover = false;
    let mut editing_text_active_or_blurred = false;
    let mut zone = FocusZone::new(FocusZoneId::HOME_OPTIONS);
    let area_resp = egui::Area::new(area_id)
        .order(egui::Order::Foreground)
        .fade_in(false)
        .pivot(Align2::RIGHT_BOTTOM)
        .fixed_pos(Pos2::new(anchor_right, anchor_bottom))
        .show(ui.ctx(), |ui| {
            egui::Frame::new()
                .fill(DOCK_BG)
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    let inner_w = (card_w - 24.0).max(200.0);
                    ui.set_width(inner_w);
                    egui::ScrollArea::vertical()
                        .id_salt("fn64-game-options-scroll")
                        .min_scrolled_height(max_scroll_h)
                        .max_height(max_scroll_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.y = 1.0;

                    ui.horizontal(|ui| {
                        ui.set_width(inner_w);
                        let close_reserve = 68.0;
                        ui.allocate_ui_with_layout(
                            Vec2::new((inner_w - close_reserve).max(90.0), 26.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(game.title)
                                            .font(ui_semibold(14.0))
                                            .color(TEXT),
                                    )
                                    .truncate(),
                                );
                            },
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let close_btn = form_compact_button(ui, "Close", 26.0, false);
                            zone.register_with_rect(close_btn.id, close_btn.rect);
                            if close_btn.clicked() {
                                close_popover = true;
                            }
                        });
                    });

                    if let Some(raw) = game
                        .raw_title
                        .filter(|r| !r.is_empty() && *r != game.title)
                    {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("ROM name: {raw}"))
                                    .font(mono_medium(10.5))
                                    .color(TEXT_MUTED),
                            )
                            .truncate(),
                        );
                    }

                    let year = game.year.filter(|&y| y > 0);
                    let players = game.players.map(str::trim).filter(|s| !s.is_empty());
                    let developer = game.developer.map(str::trim).filter(|s| !s.is_empty());
                    let summary = game.summary.map(str::trim).filter(|s| !s.is_empty());
                    if year.is_some()
                        || players.is_some()
                        || developer.is_some()
                        || summary.is_some()
                    {
                        ui.add_space(2.0);
                        egui::Frame::new()
                            .fill(RAIL_CARD_BG)
                            .stroke(Stroke::new(1.0, HAIRLINE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.spacing_mut().item_spacing.y = 3.0;
                                if year.is_some() || players.is_some() || developer.is_some() {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        let mut has_prev = false;
                                        if let Some(y) = year {
                                            ui.label(
                                                RichText::new(y.to_string())
                                                    .font(ui_medium(11.5))
                                                    .color(TEXT_SECONDARY),
                                            );
                                            has_prev = true;
                                        }
                                        if let Some(p) = players {
                                            if has_prev {
                                                paint_meta_dot(ui);
                                            }
                                            ui.label(
                                                RichText::new(p)
                                                    .font(ui_medium(11.5))
                                                    .color(TEXT_SECONDARY),
                                            );
                                            has_prev = true;
                                        }
                                        if let Some(dev) = developer {
                                            if has_prev {
                                                paint_meta_dot(ui);
                                            }
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(dev)
                                                        .font(ui_regular(11.5))
                                                        .color(TEXT_MUTED),
                                                )
                                                .truncate(),
                                            );
                                        }
                                    });
                                }
                                if let Some(text) = summary {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(text)
                                                .font(ui_regular(11.5))
                                                .color(TEXT_SECONDARY),
                                        )
                                        .wrap(),
                                    );
                                }
                            });
                    }

                    let field_w = (inner_w - 118.0).max(110.0);

                    // Rename display title (persisted in fn64.toml)
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("Display title")
                            .font(ui_medium(11.0))
                            .color(TEXT_SECONDARY),
                    );
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let title_id = form_text_input_id(ui, "options-title");
                        let title_out = form_text_input(
                            ui,
                            "options-title",
                            &mut state.options_title_buf,
                            FormTextInputOptions::default()
                                .with_placeholder("Custom display title")
                                .with_width(field_w)
                                .with_char_limit(TITLE_CHAR_LIMIT)
                                .with_dpad_focused(state.focus.is_focused_visible(title_id)),
                            Some(&mut zone),
                        );
                        if title_out.response.has_focus() || title_out.response.lost_focus() {
                            editing_text_active_or_blurred = true;
                        }
                        let save_btn = form_compact_button(ui, "Save", FORM_INPUT_HEIGHT, false);
                        zone.register_with_rect(save_btn.id, save_btn.rect);
                        if title_out.submitted || save_btn.clicked() {
                            let trimmed = state.options_title_buf.trim();
                            commands.push(CouchCommand::SetGameTitle {
                                id: id.clone(),
                                title: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                            });
                        }
                        let reset_btn = form_compact_button(ui, "Reset", FORM_INPUT_HEIGHT, false);
                        zone.register_with_rect(reset_btn.id, reset_btn.rect);
                        if reset_btn.clicked() {
                            commands.push(CouchCommand::SetGameTitle {
                                id: id.clone(),
                                title: None,
                            });
                            state.options_edit_game_id = None;
                        }
                    });

                    // Genre metadata override (persisted in fn64.toml)
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("Genre")
                            .font(ui_medium(11.0))
                            .color(TEXT_SECONDARY),
                    );
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let genre_id = form_text_input_id(ui, "options-genre");
                        let genre_out = form_text_input(
                            ui,
                            "options-genre",
                            &mut state.options_genre_buf,
                            FormTextInputOptions::default()
                                .with_placeholder("Racing, Sports, Action...")
                                .with_width(field_w)
                                .with_char_limit(GENRE_CHAR_LIMIT)
                                .with_dpad_focused(state.focus.is_focused_visible(genre_id)),
                            Some(&mut zone),
                        );
                        if genre_out.response.has_focus() || genre_out.response.lost_focus() {
                            editing_text_active_or_blurred = true;
                        }
                        let save_btn = form_compact_button(ui, "Save", FORM_INPUT_HEIGHT, false);
                        zone.register_with_rect(save_btn.id, save_btn.rect);
                        if genre_out.submitted || save_btn.clicked() {
                            let trimmed = state.options_genre_buf.trim();
                            commands.push(CouchCommand::SetGameGenre {
                                id: id.clone(),
                                genre: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                            });
                        }
                        let reset_btn = form_compact_button(ui, "Reset", FORM_INPUT_HEIGHT, false);
                        zone.register_with_rect(reset_btn.id, reset_btn.rect);
                        if reset_btn.clicked() {
                            commands.push(CouchCommand::SetGameGenre {
                                id: id.clone(),
                                genre: None,
                            });
                            state.options_edit_game_id = None;
                        }
                    });

                    let section_divider = |ui: &mut Ui, _heading: &str| {
                        ui.add_space(3.0);
                        let r = ui.available_rect_before_wrap();
                        hline(ui, r, ui.cursor().top());
                        ui.add_space(3.0);
                    };

                    // Group 1: Play & Online
                    section_divider(ui, "PLAY & ONLINE");
                    let online_label = if snapshot.room.is_some_and(|room| room.is_host) {
                        "Use in Online Room"
                    } else {
                        "Play Online"
                    };
                    let online_row = form_menu_row(
                        ui,
                        "opt-play-online",
                        online_label,
                        FormMenuRowOptions::default()
                            .with_hint(Some("Host Room"))
                            .with_chevron(true),
                        Some(&mut zone),
                    );
                    if online_row.activated {
                        if snapshot.room.is_some_and(|room| room.is_host) {
                            commands.push(CouchCommand::HostOnline {
                                id: id.clone(),
                                private: false,
                            });
                        }
                        state.tab = HomeTab::Multiplayer;
                        close_popover = true;
                    }

                    let fav_row = form_menu_row(
                        ui,
                        "opt-favorite",
                        if game.favorite {
                            "Remove from Favorites"
                        } else {
                            "Add to Favorites"
                        },
                        FormMenuRowOptions::default(),
                        Some(&mut zone),
                    );
                    if fav_row.activated {
                        commands.push(CouchCommand::ToggleFavorite { id: id.clone() });
                        close_popover = true;
                    }

                    if game.available {
                        let cold_row = form_menu_row(
                            ui,
                            "opt-cold-boot",
                            "Cold Boot",
                            FormMenuRowOptions::default().with_hint(Some("Skip resume")),
                            Some(&mut zone),
                        );
                        if cold_row.activated {
                            commands.push(CouchCommand::ColdBoot { id: id.clone() });
                            close_popover = true;
                        }
                    } else {
                        let repair_row = form_menu_row(
                            ui,
                            "opt-repair-rom",
                            "Locate / Relink ROM...",
                            FormMenuRowOptions::default().with_chevron(true),
                            Some(&mut zone),
                        );
                        if repair_row.activated {
                            commands.push(CouchCommand::RepairMissingRom { id: id.clone() });
                            close_popover = true;
                        }
                    }

                    // Group 2: Saves & Media
                    section_divider(ui, "SAVES & MEDIA");
                    let saves_row = form_menu_row(
                        ui,
                        "opt-manage-saves",
                        "Manage Saves & Cheats",
                        FormMenuRowOptions::default().with_chevron(true),
                        Some(&mut zone),
                    );
                    if saves_row.activated {
                        commands.push(CouchCommand::ManageSaves { id: id.clone() });
                        close_popover = true;
                    }

                    let files_row = form_menu_row(
                        ui,
                        "opt-show-save-files",
                        "Show Save Files",
                        FormMenuRowOptions::default(),
                        Some(&mut zone),
                    );
                    if files_row.activated {
                        commands.push(CouchCommand::ShowSaveFiles {
                            id: Some(id.clone()),
                        });
                        close_popover = true;
                    }

                    let cover_row = form_menu_row(
                        ui,
                        "opt-change-cover",
                        "Change Cover Art...",
                        FormMenuRowOptions::default(),
                        Some(&mut zone),
                    );
                    if cover_row.activated {
                        commands.push(CouchCommand::ChooseCustomCover { id: id.clone() });
                        close_popover = true;
                    }

                    let reset_cover_row = form_menu_row(
                        ui,
                        "opt-reset-cover",
                        "Reset Cover",
                        FormMenuRowOptions::default().with_enabled(game.has_custom_cover),
                        Some(&mut zone),
                    );
                    if reset_cover_row.activated {
                        commands.push(CouchCommand::ClearCustomCover { id: id.clone() });
                        close_popover = true;
                    }

                    let mod_row = form_menu_row(
                        ui,
                        "opt-mod-profile",
                        "Mod Profile...",
                        FormMenuRowOptions::default()
                            .with_hint(Some("Offline"))
                            .with_chevron(true),
                        Some(&mut zone),
                    );
                    if mod_row.response.hovered() || mod_row.response.has_focus() {
                        mod_row.response.show_tooltip_text(
                            "Preview your mods and play offline with separate saves.",
                        );
                    }
                    if mod_row.activated {
                        commands.push(CouchCommand::ChooseModProfile { id: id.clone() });
                        close_popover = true;
                    }

                    // Group 3: Native AOT
                    section_divider(ui, "NATIVE AOT");
                    if let NativeStatus::Failed { reason } = game.native {
                        ui.label(
                            RichText::new(format!("Native build failed: {reason}"))
                                .font(ui_regular(11.5))
                                .color(ALERT),
                        );
                    } else if matches!(game.native, NativeStatus::Unavailable) {
                        if let Some(note) = snapshot.engine_unavailable_note {
                            ui.label(
                                RichText::new(note)
                                    .font(ui_regular(11.5))
                                    .color(TEXT_MUTED),
                            );
                        }
                    }
                    if game.native.can_compile() {
                        let build_row = form_menu_row(
                            ui,
                            "opt-build-native",
                            BUILD_NATIVE,
                            FormMenuRowOptions::default().with_dot(Some(BUILDING)),
                            Some(&mut zone),
                        );
                        if build_row.activated {
                            commands.push(CouchCommand::CompileNative { id: id.clone() });
                            close_popover = true;
                        }
                    }
                    if game.native.in_progress() {
                        let stop_row = form_menu_row(
                            ui,
                            "opt-stop-native",
                            STOP_NATIVE,
                            FormMenuRowOptions::default().with_dot(Some(BUILDING)),
                            Some(&mut zone),
                        );
                        if stop_row.activated {
                            commands.push(CouchCommand::StopNative { id: id.clone() });
                            close_popover = true;
                        }
                    }
                    if matches!(game.native, NativeStatus::Declined) {
                        let use_native_row = form_menu_row(
                            ui,
                            "opt-use-native",
                            "Use Native",
                            FormMenuRowOptions::default().with_dot(Some(READY)),
                            Some(&mut zone),
                        );
                        if use_native_row.activated {
                            commands.push(CouchCommand::ChooseEngine {
                                id: id.clone(),
                                mode: EngineMode::LocalNativeAot,
                            });
                            close_popover = true;
                        }
                    }
                        });
                });
        });

    state.focus.register_zone(zone);

    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        if editing_text_active_or_blurred {
            ui.ctx().memory_mut(|m| {
                if let Some(focused) = m.focused() {
                    m.surrender_focus(focused);
                }
            });
        } else {
            close_popover = true;
        }
    }
    if ui.input(|i| i.pointer.any_pressed()) {
        if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
            if !area_resp.response.rect.contains(pos) && !anchor.contains(pos) {
                close_popover = true;
            }
        }
    }
    if close_popover {
        state.options_open = false;
    }
}

fn draw_settings_tab(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    compact: bool,
    scale_mode: &mut UiScaleMode,
    state: &mut HomeState,
    commands: &mut Vec<CouchCommand>,
) {
    let mut settings_zone = FocusZone::new(FocusZoneId::HOME_SETTINGS);
    ui.spacing_mut().item_spacing.y = 0.0;

    // Calm Obsidian Cinema Settings header.
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = if compact { 1.5 } else { 3.0 };
            ui.label(
                RichText::new("Settings")
                    .font(display_font(if compact { 19.0 } else { 24.0 }))
                    .color(TEXT),
            );
            ui.label(
                RichText::new("Display defaults, audio, controllers, library folders, and about.")
                    .font(ui_regular(if compact { 11.0 } else { 12.5 }))
                    .color(TEXT_MUTED),
            );
        });
    });
    ui.add_space(if compact { 10.0 } else { 16.0 });

    let avail_w = ui.available_width();
    let two_col = avail_w >= SETTINGS_TWO_COL_THRESHOLD;
    let col_gap = 18.0;
    let section_gap = if compact { 10.0 } else { 14.0 };
    let hs = snapshot.home_settings;

    if two_col {
        let col_w = ((avail_w - col_gap) * 0.5).floor();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = col_gap;
            ui.vertical(|ui| {
                ui.set_width(col_w);
                ui.spacing_mut().item_spacing.y = 0.0;
                draw_settings_display_section(
                    ui,
                    hs,
                    compact,
                    scale_mode,
                    &mut settings_zone,
                    commands,
                );
                if let Some(settings) = hs {
                    ui.add_space(section_gap);
                    draw_settings_audio_section(
                        ui,
                        settings,
                        compact,
                        &mut state.volume_slider,
                        &mut settings_zone,
                        commands,
                    );
                    ui.add_space(section_gap);
                    draw_settings_controllers_section(
                        ui,
                        snapshot,
                        settings,
                        compact,
                        &mut state.controls_open,
                        &mut settings_zone,
                        commands,
                    );
                } else {
                    ui.add_space(section_gap);
                    draw_settings_about_section(ui, snapshot, hs, compact, &mut settings_zone, commands);
                }
            });
            ui.vertical(|ui| {
                ui.set_width(col_w);
                ui.spacing_mut().item_spacing.y = 0.0;
                draw_settings_library_section(
                    ui,
                    snapshot,
                    hs,
                    compact,
                    &mut settings_zone,
                    commands,
                );
                ui.add_space(section_gap);
                draw_settings_native_section(
                    ui,
                    snapshot,
                    compact,
                    &mut state.build_queue_open,
                    &mut settings_zone,
                    commands,
                );
                if hs.is_some() {
                    ui.add_space(section_gap);
                    draw_settings_about_section(
                        ui,
                        snapshot,
                        hs,
                        compact,
                        &mut settings_zone,
                        commands,
                    );
                }
            });
        });
    } else {
        draw_settings_display_section(ui, hs, compact, scale_mode, &mut settings_zone, commands);
        if let Some(settings) = hs {
            ui.add_space(section_gap);
            draw_settings_audio_section(
                ui,
                settings,
                compact,
                &mut state.volume_slider,
                &mut settings_zone,
                commands,
            );
            ui.add_space(section_gap);
            draw_settings_controllers_section(
                ui,
                snapshot,
                settings,
                compact,
                &mut state.controls_open,
                &mut settings_zone,
                commands,
            );
        }
        ui.add_space(section_gap);
        draw_settings_library_section(ui, snapshot, hs, compact, &mut settings_zone, commands);
        ui.add_space(section_gap);
        draw_settings_native_section(
            ui,
            snapshot,
            compact,
            &mut state.build_queue_open,
            &mut settings_zone,
            commands,
        );
        ui.add_space(section_gap);
        draw_settings_about_section(ui, snapshot, hs, compact, &mut settings_zone, commands);
    }

    if let Some(queue) = snapshot.build_queue.filter(|q| q.has_items()) {
        ui.add_space(section_gap);
        let _ = draw_build_queue_card(ui, &queue, compact, false, &mut settings_zone, commands);
    }

    if let Some(center) = &snapshot.build_center {
        ui.add_space(section_gap);
        draw_build_center(ui, center, &mut settings_zone, commands);
    }

    if let Some(focused_id) = ui.ctx().memory(|m| m.focused()) {
        if let Some(rect) = settings_zone.control_rect(focused_id) {
            if !ui.clip_rect().contains_rect(rect) {
                ui.scroll_to_rect(rect, Some(egui::Align::Center));
            }
        }
    }

    ui.add_space(12.0);
    state.focus.register_zone(settings_zone);
}

fn settings_section(ui: &mut Ui, title: &str, compact: bool, body: impl FnOnce(&mut Ui)) {
    let margin = if compact { 12i8 } else { 15i8 };
    egui::Frame::new()
        .fill(RAIL_CARD_BG)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(if compact { 10 } else { 12 }))
        .inner_margin(egui::Margin::same(margin))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = if compact { 7.0 } else { 9.0 };
            ui.label(
                RichText::new(title)
                    .font(mono_semibold(if compact { 10.0 } else { 10.5 }))
                    .color(TEXT_MUTED),
            );
            body(ui);
        });
}

fn settings_row_divider(ui: &mut Ui) {
    let rect = ui.available_rect_before_wrap();
    hline(ui, rect, ui.cursor().top());
    ui.add_space(1.0);
}

fn measure_segmented_inline_width<T: Copy + PartialEq>(
    ui: &Ui,
    current: T,
    choices: &[(T, &str)],
) -> f32 {
    let gap = 4.0;
    let pad_x = 11.0;
    let frame_pad = 4.0;
    let sum: f32 = choices
        .iter()
        .map(|&(value, label)| {
            let font = if value == current {
                ui_semibold(12.0)
            } else {
                ui_medium(12.0)
            };
            let w = ui
                .painter()
                .layout_no_wrap(label.to_owned(), font, TEXT)
                .size()
                .x;
            (w + pad_x * 2.0).max(40.0)
        })
        .sum();
    sum + gap * (choices.len().saturating_sub(1) as f32) + frame_pad * 2.0
}

fn draw_settings_segmented_row<T: Copy + PartialEq>(
    ui: &mut Ui,
    label: &str,
    current: T,
    choices: &[(T, &str)],
    compact: bool,
    zone: &mut FocusZone,
) -> Option<T> {
    let label_w = ui
        .painter()
        .layout_no_wrap(label.to_owned(), ui_medium(12.5), TEXT_SECONDARY)
        .size()
        .x;
    let seg_w = measure_segmented_inline_width(ui, current, choices);
    let stack = compact || label_w + 12.0 + seg_w > ui.available_width();
    if stack {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.label(
                RichText::new(label)
                    .font(ui_medium(12.0))
                    .color(TEXT_SECONDARY),
            );
            form_segmented(
                ui,
                label,
                current,
                choices,
                FormSegmentedOptions::inline().with_height(32.0),
                Some(zone),
            )
        })
        .inner
    } else {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(label)
                    .font(ui_medium(12.5))
                    .color(TEXT_SECONDARY),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                form_segmented(
                    ui,
                    label,
                    current,
                    choices,
                    FormSegmentedOptions::inline().with_height(32.0),
                    Some(zone),
                )
            })
            .inner
        })
        .inner
    }
}

fn settings_action_button(
    ui: &mut Ui,
    label: &str,
    _compact: bool,
    zone: &mut FocusZone,
) -> egui::Response {
    let response = form_compact_button(ui, label, 32.0, false);
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    zone.register_with_rect(response.id, response.rect);
    response
}

fn draw_settings_display_section(
    ui: &mut Ui,
    hs: Option<HomeSettingsUi<'_>>,
    compact: bool,
    scale_mode: &mut UiScaleMode,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    settings_section(ui, "DISPLAY DEFAULTS", compact, |ui| {
        if let Some(picked) = draw_settings_segmented_row(
            ui,
            "Interface Scale",
            *scale_mode,
            &[
                (UiScaleMode::Compact, UiScaleMode::Compact.label()),
                (UiScaleMode::Couch, UiScaleMode::Couch.label()),
                (UiScaleMode::Tv, UiScaleMode::Tv.label()),
            ],
            compact,
            zone,
        ) {
            *scale_mode = picked;
            commands.push(CouchCommand::SetUiScaleMode(picked));
            ui.ctx().request_repaint();
        }

        let Some(settings) = hs else {
            return;
        };

        settings_row_divider(ui);
        let aspect_current = match settings.aspect {
            GameAspect::Wide16x9 => GameAspect::Wide16x9,
            GameAspect::Ultra21x9 => GameAspect::Ultra21x9,
            GameAspect::FourThree | GameAspect::Fill => GameAspect::FourThree,
        };
        if let Some(picked) = draw_settings_segmented_row(
            ui,
            "Aspect Ratio",
            aspect_current,
            &[
                (GameAspect::FourThree, "4:3"),
                (GameAspect::Wide16x9, "16:9"),
                (GameAspect::Ultra21x9, "21:9"),
            ],
            compact,
            zone,
        ) {
            commands.push(CouchCommand::SetAspect(picked));
        }

        settings_row_divider(ui);
        if let Some(picked) = draw_settings_segmented_row(
            ui,
            "Smooth edges",
            settings.msaa,
            &[
                (crate::MsaaMode::Off, "Off"),
                (crate::MsaaMode::X4, "4x MSAA"),
            ],
            compact,
            zone,
        ) {
            commands.push(CouchCommand::SetMsaa(picked));
        }

        settings_row_divider(ui);
        let filter_current = match settings.filter {
            ViewFilter::Clean => ViewFilter::Clean,
            ViewFilter::N64Blur => ViewFilter::N64Blur,
            ViewFilter::CrtScanlines | ViewFilter::ApertureGrille | ViewFilter::StudioMonitorCrt => {
                ViewFilter::CrtScanlines
            }
        };
        if let Some(picked) = draw_settings_segmented_row(
            ui,
            "Display Filter",
            filter_current,
            &[
                (ViewFilter::Clean, "Clean"),
                (ViewFilter::CrtScanlines, "CRT"),
                (ViewFilter::N64Blur, "N64 Blur"),
            ],
            compact,
            zone,
        ) {
            commands.push(CouchCommand::SetFilter(picked));
        }
    });
}

fn draw_settings_audio_section(
    ui: &mut Ui,
    settings: HomeSettingsUi<'_>,
    compact: bool,
    volume_slider_slot: &mut Option<egui::Id>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    settings_section(ui, "AUDIO", compact, |ui| {
        let mut vol = f32::from(settings.volume_percent);
        let readout = if settings.muted {
            "Muted".to_owned()
        } else {
            format!("{}%", settings.volume_percent)
        };
        let (slider_out, mute_clicked) = form_slider_row_with_action(
            ui,
            "settings-game-volume",
            "Game Volume",
            &mut vol,
            FormSliderOptions::range(0.0, 100.0)
                .with_step(1.0)
                .with_readout_width(48.0)
                .with_readout(Some(&readout)),
            Some(zone),
            |ui, action_zone| {
                let mute_label = if settings.muted { "Unmute" } else { "Mute" };
                let btn = form_compact_button(ui, mute_label, 32.0, false);
                if btn.gained_focus() {
                    btn.scroll_to_me(None);
                }
                if let Some(z) = action_zone {
                    z.register_with_rect(btn.id, btn.rect);
                }
                btn.clicked()
            },
        );
        *volume_slider_slot = Some(slider_out.response.id);
        if mute_clicked {
            commands.push(CouchCommand::GameAudio(GameAudioChange::Mute(
                !settings.muted,
            )));
        }
        if slider_out.changed || slider_out.commit {
            let percent = vol.round().clamp(0.0, 100.0) as u8;
            commands.push(CouchCommand::GameAudio(GameAudioChange::Volume {
                percent,
                commit: slider_out.commit,
            }));
        }

        settings_row_divider(ui);
        if let Some(picked) = draw_settings_segmented_row(
            ui,
            "Latency Preset",
            settings.latency_preset,
            &[
                (LatencyPresetChoice::Safe, "Safe (80 ms)"),
                (LatencyPresetChoice::Low, "Low (40 ms)"),
            ],
            compact,
            zone,
        ) {
            commands.push(CouchCommand::SetLatencyPreset(picked));
        }

        settings_row_divider(ui);
        if let Some(next) = form_toggle_row(
            ui,
            "settings-mute-unfocus",
            "Mute when unfocused",
            settings.mute_on_unfocus,
            FormToggleOptions::default().with_fill(Some(SURFACE)),
            Some(zone),
        ) {
            commands.push(CouchCommand::SetMuteOnUnfocus(next));
        }
    });
}

fn home_settings_controller_profile(snapshot: &CouchHomeSnapshot<'_>) -> ControllerProfile {
    if let Some(inspector) = snapshot.controls_inspector.as_ref() {
        return inspector.ports[0].effective_profile;
    }
    match snapshot.glyph_set {
        InputGlyphSet::ClassicSixButton => ControllerProfile::NsoN64,
        InputGlyphSet::ShapeButtons => ControllerProfile::PlayStation,
        InputGlyphSet::StandardAbxy => ControllerProfile::Xbox,
        InputGlyphSet::KeyboardMouse => ControllerProfile::Keyboard,
    }
}

fn draw_settings_controllers_section(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    settings: HomeSettingsUi<'_>,
    compact: bool,
    open_controls_out: &mut bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    settings_section(ui, "CONTROLLERS", compact, |ui| {
        ui.horizontal(|ui| {
            let connected = snapshot.controller.is_some();
            status_dot(ui, if connected { READY } else { TEXT_MUTED });
            let label = match snapshot.controller {
                Some(name) => format!("P1: {name}"),
                None => "P1: Keyboard (no controller detected)".to_owned(),
            };
            ui.add(
                egui::Label::new(
                    RichText::new(label)
                        .font(ui_medium(if compact { 11.5 } else { 12.5 }))
                        .color(if connected { TEXT } else { TEXT_SECONDARY }),
                )
                .truncate(),
            );
        });

        settings_row_divider(ui);
        // Pass the true stored `controller_preset` (never a clamped fallback) so
        // an NSO N64 pad with a hidden dual-stick preset stored can still click
        // "Original N64" and emit SelectControllerPreset(ClassicSixButton).
        let profile = home_settings_controller_profile(snapshot);
        let preset_choices = visible_couch_presets_for_profile(profile);
        if let Some(picked) = draw_settings_segmented_row(
            ui,
            "Layout Preset",
            settings.controller_preset,
            preset_choices,
            compact,
            zone,
        ) {
            commands.push(CouchCommand::SelectControllerPreset(picked));
        }

        settings_row_divider(ui);
        // Align Home deadzone with Controller Studio: exact 5%..=25% stepper
        // with 32x32 +/- targets and a fixed 40 pt mono value reserve.
        let dz = settings
            .deadzone_percent
            .clamp(DEADZONE_MIN_PERCENT, DEADZONE_MAX_PERCENT);
        let can_dec = dz > DEADZONE_MIN_PERCENT;
        let can_inc = dz < DEADZONE_MAX_PERCENT;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Stick Deadzone")
                    .font(ui_medium(12.5))
                    .color(TEXT_SECONDARY),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let plus = ui.add_enabled(
                    can_inc,
                    egui::Button::new(RichText::new("+").font(mono_medium(14.0)).color(TEXT))
                        .fill(SURFACE_ELEVATED)
                        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                        .corner_radius(CornerRadius::same(FORM_RADIUS_CONTROL))
                        .min_size(Vec2::splat(32.0)),
                );
                if plus.gained_focus()
                    || (plus.has_focus() && !ui.clip_rect().contains_rect(plus.rect))
                {
                    plus.scroll_to_me(Some(egui::Align::Center));
                }
                paint_focus_ring_with_radius(ui, &plus, FORM_RADIUS_CONTROL);
                let (val_rect, _) =
                    ui.allocate_exact_size(Vec2::new(40.0, 32.0), Sense::hover());
                ui.painter().text(
                    val_rect.center(),
                    Align2::CENTER_CENTER,
                    format!("{dz}%"),
                    mono_medium(12.5),
                    TEXT,
                );
                let minus = ui.add_enabled(
                    can_dec,
                    egui::Button::new(RichText::new("-").font(mono_medium(14.0)).color(TEXT))
                        .fill(SURFACE_ELEVATED)
                        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                        .corner_radius(CornerRadius::same(FORM_RADIUS_CONTROL))
                        .min_size(Vec2::splat(32.0)),
                );
                if minus.gained_focus()
                    || (minus.has_focus() && !ui.clip_rect().contains_rect(minus.rect))
                {
                    minus.scroll_to_me(Some(egui::Align::Center));
                }
                paint_focus_ring_with_radius(ui, &minus, FORM_RADIUS_CONTROL);
                zone.register_enabled_with_rect(minus.id, can_dec, minus.rect);
                zone.register_enabled_with_rect(plus.id, can_inc, plus.rect);
                if minus.clicked() {
                    let next = dz.saturating_sub(1).max(DEADZONE_MIN_PERCENT);
                    if next != dz {
                        commands.push(CouchCommand::SetStickDeadzonePercent(next));
                    }
                }
                if plus.clicked() {
                    let next = dz.saturating_add(1).min(DEADZONE_MAX_PERCENT);
                    if next != dz {
                        commands.push(CouchCommand::SetStickDeadzonePercent(next));
                    }
                }
            });
        });

        settings_row_divider(ui);
        if let Some(next) = form_toggle_row(
            ui,
            "settings-host-rumble",
            "Controller rumble",
            settings.rumble_enabled,
            FormToggleOptions::default().with_fill(Some(SURFACE)),
            Some(zone),
        ) {
            commands.push(CouchCommand::SetRumbleEnabled(next));
        }

        if snapshot.controls_inspector.is_some() {
            settings_row_divider(ui);
            let studio_btn = form_secondary_button(ui, "Configure Controls & Presets...");
            zone.register_with_rect(studio_btn.id, studio_btn.rect);
            if studio_btn.clicked() {
                *open_controls_out = true;
            }
        }
    });
}

fn draw_home_controls_inspector(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    commands: &mut Vec<CouchCommand>,
) {
    let mut zone = FocusZone::new(FocusZoneId::CONTROLLERS);
    let fallback;
    let inspector = match snapshot.controls_inspector.as_ref() {
        Some(snap) => snap,
        None => {
            fallback = crate::controls::ControlsInspectorSnapshot::default();
            &fallback
        }
    };
    let avail_h = ui.available_height();
    let mut actions = Vec::new();
    crate::controls::draw_controls_inspector(
        ui,
        crate::controls::ControlsInspectorMode::CouchFullScreen,
        inspector,
        &mut state.controls_state,
        &mut state.controls_capture,
        Some(avail_h),
        Some(&mut zone),
        &mut actions,
    );
    for action in actions {
        if matches!(action, crate::controls::ControlsAction::Close) {
            state.controls_open = false;
            state.controls_capture = None;
            state.controls_state.reset_subscreen();
        } else {
            push_controls_action_as_couch_command(action, commands);
        }
    }
    state.focus.register_zone(zone);
}

fn push_controls_action_as_couch_command(
    action: crate::controls::ControlsAction,
    commands: &mut Vec<CouchCommand>,
) {
    use crate::controls::ControlsAction;
    match action {
        ControlsAction::SelectPort(port) => {
            commands.push(CouchCommand::SelectControllerPort(port));
        }
        ControlsAction::SetScope(scope) => {
            commands.push(CouchCommand::SetControlScope(scope));
        }
        ControlsAction::SetProfileOverride { port, profile } => {
            commands.push(CouchCommand::SetControllerProfileOverride { port, profile });
        }
        ControlsAction::SelectPreset(id) => {
            commands.push(CouchCommand::SelectControlPresetById(id));
        }
        ControlsAction::SwapPhysicalButton {
            port,
            physical,
            target,
        } => {
            commands.push(CouchCommand::SwapPhysicalPadButton {
                port,
                physical,
                target,
            });
        }
        ControlsAction::UseGlobalForGame => {
            commands.push(CouchCommand::UseGlobalControlsForGame);
        }
        ControlsAction::KeepForGameOnly => {
            commands.push(CouchCommand::KeepControlsForGameOnly);
        }
        ControlsAction::KeepForEveryGame => {
            commands.push(CouchCommand::KeepControlsForEveryGame);
        }
        ControlsAction::UndoDraft => {
            commands.push(CouchCommand::UndoControlsDraft);
        }
        ControlsAction::Close => {}
        ControlsAction::SaveCustomPreset { name } => {
            commands.push(CouchCommand::SaveCustomControlPreset { name });
        }
        ControlsAction::DuplicatePreset {
            source_id,
            new_name,
        } => {
            commands.push(CouchCommand::DuplicateControlPreset {
                source_id,
                new_name,
            });
        }
        ControlsAction::RenameCustomPreset { id, new_name } => {
            commands.push(CouchCommand::RenameCustomControlPreset { id, new_name });
        }
        ControlsAction::DeleteCustomPreset { id } => {
            commands.push(CouchCommand::DeleteCustomControlPreset { id });
        }
        ControlsAction::ResetToDefault => {
            commands.push(CouchCommand::ResetControlsToDefault);
        }
        ControlsAction::ArmCapture(cap) => match cap {
            crate::model::Capture::Pad(btn) => {
                commands.push(CouchCommand::BeginButtonRemap(btn));
            }
            crate::model::Capture::Key(target) => {
                commands.push(CouchCommand::BeginKeyRemap(target));
            }
        },
        ControlsAction::ClearKeyBind(target) => match target {
            crate::model::BindTarget::Button(button) => {
                commands.push(CouchCommand::ClearButtonBinding {
                    button,
                    gamepad: false,
                });
            }
            crate::model::BindTarget::Stick(dir) => {
                commands.push(CouchCommand::ClearStickKeyBinding(dir));
            }
        },
        ControlsAction::ClearPadBind(button) => {
            commands.push(CouchCommand::ClearButtonBinding {
                button,
                gamepad: true,
            });
        }
        ControlsAction::CancelCapture => {
            commands.push(CouchCommand::CancelButtonRemap);
        }
        ControlsAction::SetDeadzone { deadzone, .. } => {
            let pct = (deadzone.clamp(0.05, 0.25) * 100.0).round() as u8;
            commands.push(CouchCommand::SetStickDeadzonePercent(pct));
        }
        ControlsAction::CalibrateStick => commands.push(CouchCommand::BeginStickCalibration),
        ControlsAction::SaveStickCalibration | ControlsAction::CancelStickCalibration => {}
        ControlsAction::ResetStickCalibration => {
            commands.push(CouchCommand::ResetStickCalibration);
        }
        ControlsAction::SetPak(choice) => commands.push(CouchCommand::SetP1Accessory(choice)),
        ControlsAction::RestartForPak => commands.push(CouchCommand::RestartForAccessory),
        ControlsAction::SetRumbleEnabled(enabled) => {
            commands.push(CouchCommand::SetRumbleEnabled(enabled));
        }
        ControlsAction::TestRumble { port } => {
            commands.push(CouchCommand::TestPortRumble { port });
        }
    }
}

fn draw_settings_library_section(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    hs: Option<HomeSettingsUi<'_>>,
    compact: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    settings_section(ui, "LIBRARY & ARTWORK", compact, |ui| {
        if let Some(next) = form_toggle_row(
            ui,
            "settings-auto-fetch-art",
            "Fetch Box Art Automatically",
            snapshot.auto_fetch_art,
            FormToggleOptions::default()
                .with_subtitle(Some("Finds box art for your games."))
                .with_fill(Some(SURFACE)),
            Some(zone),
        ) {
            commands.push(CouchCommand::SetAutoFetchArt(next));
        }

        if let Some(save) = snapshot.ftue.as_ref().map(|f| f.auto_save_on_exit) {
            settings_row_divider(ui);
            if let Some(next) = form_toggle_row(
                ui,
                "settings-auto-save-exit",
                "Auto-save on exit",
                save,
                FormToggleOptions::default().with_fill(Some(SURFACE)),
                Some(zone),
            ) {
                commands.push(CouchCommand::SetAutoSaveEnabled(next));
            }
        }

        if let Some(settings) = hs {
            settings_row_divider(ui);
            ui.label(
                RichText::new("Library Folders")
                    .font(ui_medium(if compact { 11.5 } else { 12.0 }))
                    .color(TEXT_SECONDARY),
            );
            egui::Frame::new()
                .fill(SURFACE)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 5.0;
                    if !settings.default_roms_dir.is_empty() {
                        ui.horizontal(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new("Default")
                                            .font(mono_medium(10.0))
                                            .color(TEXT_MUTED),
                                    );
                                    ui.with_layout(
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(settings.default_roms_dir)
                                                        .font(mono_medium(11.0))
                                                        .color(TEXT_SECONDARY),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );
                                },
                            );
                        });
                    }
                    for folder in settings.library_folders {
                        ui.horizontal(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let remove = form_compact_button(ui, "Remove", 32.0, true);
                                    if remove.gained_focus() {
                                        remove.scroll_to_me(None);
                                    }
                                    zone.register_with_rect(remove.id, remove.rect);
                                    if remove.clicked() {
                                        commands.push(CouchCommand::RemoveLibraryFolder(
                                            PathBuf::from(folder),
                                        ));
                                    }
                                    ui.with_layout(
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(*folder)
                                                        .font(mono_medium(11.0))
                                                        .color(TEXT),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );
                                },
                            );
                        });
                    }
                });
        }

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            if settings_action_button(ui, "Add Folder...", compact, zone).clicked() {
                commands.push(CouchCommand::AddLibraryFolder);
            }
            if settings_action_button(ui, "Open ROM...", compact, zone).clicked() {
                commands.push(CouchCommand::OpenRomDialog);
            }
            if settings_action_button(ui, "Browse Free Games", compact, zone).clicked() {
                commands.push(CouchCommand::OpenFreeGames);
            }
            if settings_action_button(ui, "Show Save Files", compact, zone).clicked() {
                commands.push(CouchCommand::ShowSaveFiles { id: None });
            }
        });
    });
}

fn draw_settings_native_section(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    compact: bool,
    build_queue_open: &mut bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let unbuilt_count = snapshot
        .games
        .iter()
        .filter(|game| game.available && game.native.can_compile())
        .count();
    let has_queue_items = snapshot.build_queue.is_some_and(|q| q.has_items());
    if snapshot.engine_unavailable_note.is_none()
        && snapshot.automatic_native.is_none()
        && unbuilt_count == 0
        && !has_queue_items
    {
        return;
    }
    settings_section(ui, "NATIVE ENGINE", compact, |ui| {
        if let Some(note) = snapshot.engine_unavailable_note {
            ui.label(
                RichText::new(note)
                    .font(ui_regular(if compact { 11.5 } else { 12.0 }))
                    .color(TEXT_SECONDARY),
            );
        }
        if let Some(on) = snapshot.automatic_native {
            if let Some(next) = form_toggle_row(
                ui,
                "settings-automatic-native",
                "Build native versions automatically",
                on,
                FormToggleOptions::default().with_fill(Some(SURFACE)),
                Some(zone),
            ) {
                commands.push(CouchCommand::SetAutomaticNative(next));
            }
        }
        if let Some(queue) = snapshot.build_queue {
            let choices: [(BuildConcurrency, &str); 3] = [
                (BuildConcurrency::Auto, "Auto"),
                (BuildConcurrency::One, "1"),
                (BuildConcurrency::Two, "2"),
            ];
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                ui.label(
                    RichText::new("Build concurrency")
                        .font(ui_medium(if compact { 12.0 } else { 13.0 }))
                        .color(TEXT),
                );
                if let Some(next) = form_segmented(
                    ui,
                    "settings-build-concurrency",
                    queue.concurrency,
                    &choices,
                    FormSegmentedOptions {
                        height: 32.0,
                        ..FormSegmentedOptions::inline()
                    },
                    Some(zone),
                ) {
                    commands.push(CouchCommand::SetBuildConcurrency(next));
                }
            });
        }
        if unbuilt_count > 0 || has_queue_items {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                if unbuilt_count > 0 {
                    let label = format!("Compile All ({unbuilt_count})");
                    if settings_action_button(ui, &label, compact, zone).clicked() {
                        *build_queue_open = true;
                        commands.push(CouchCommand::CompileAllNative);
                    }
                }
                if has_queue_items
                    && settings_action_button(ui, "Open Build Queue", compact, zone).clicked()
                {
                    *build_queue_open = true;
                }
            });
        }
    });
}

fn draw_settings_about_section(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    hs: Option<HomeSettingsUi<'_>>,
    compact: bool,
    _zone: &mut FocusZone,
    _commands: &mut Vec<CouchCommand>,
) {
    settings_section(ui, "UPDATES & ABOUT", compact, |ui| {
        let version = hs
            .map(|s| s.app_version)
            .filter(|v| !v.is_empty())
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        let engine = hs
            .map(|s| s.engine_summary)
            .filter(|e| !e.is_empty())
            .unwrap_or(if snapshot.automatic_native.is_some() {
                "Native AOT"
            } else {
                "Needs Native Setup"
            });
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("fn64 v{version}"))
                    .font(ui_semibold(if compact { 12.5 } else { 13.5 }))
                    .color(TEXT),
            );
            paint_meta_dot(ui);
            ui.label(
                RichText::new(engine)
                    .font(mono_medium(if compact { 10.5 } else { 11.5 }))
                    .color(TEXT_SECONDARY),
            );
        });
        ui.label(
            RichText::new(
                "No automatic background update checks. Download verified releases directly from fn64.app.",
            )
            .font(ui_regular(if compact { 11.0 } else { 12.0 }))
            .color(TEXT_MUTED),
        );
    });
}

fn draw_mod_profile_preview(
    ui: &mut Ui,
    preview: &ModProfilePreviewUi<'_>,
    focus: &mut FocusGraph,
    commands: &mut Vec<CouchCommand>,
) {
    let mut zone = FocusZone::new(FocusZoneId::MOD_PREVIEW);
    card_frame().show(ui, |ui| {
        let avail_w = ui.available_width();
        ui.set_width(avail_w);
        ui.spacing_mut().item_spacing.y = 8.0;

        ui.label(
            RichText::new(format!("Mod Profile Preview - {}", preview.profile_id))
                .font(display_font(22.0))
                .color(TEXT),
        );
        ui.label(
            RichText::new("Isolated offline dynamic runtime")
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
        );

        // Structured key-value spec grid (120 pt muted label column + value column).
        let label_col_w = 120.0_f32.min(avail_w * 0.35);
        let value_col_w = (avail_w - label_col_w - 32.0).max(120.0);
        egui::Frame::new()
            .fill(RAIL_CARD_BG)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                let spec_rows = [
                    ("Source ROM", preview.source_summary, false),
                    ("Derived ROM", preview.derived_summary, false),
                    ("Effects", preview.effects_summary, false),
                    ("Permissions", preview.permissions_summary, false),
                    ("Isolated save", preview.save_location, true),
                ];
                for (idx, (key, val, is_mono)) in spec_rows.into_iter().enumerate() {
                    if idx > 0 {
                        let r = ui.available_rect_before_wrap();
                        hline(ui, r, ui.cursor().top());
                        ui.add_space(2.0);
                    }
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.allocate_ui_with_layout(
                            Vec2::new(label_col_w, 18.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.label(
                                    RichText::new(key)
                                        .font(ui_medium(12.0))
                                        .color(TEXT_MUTED),
                                );
                            },
                        );
                        ui.vertical(|ui| {
                            ui.set_width(value_col_w);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(val)
                                        .font(if is_mono {
                                            mono_medium(11.5)
                                        } else {
                                            ui_regular(12.5)
                                        })
                                        .color(TEXT_SECONDARY),
                                )
                                .wrap(),
                            );
                        });
                    });
                }
            });

        if let Some(conflicts) = preview.conflicts_summary {
            egui::Frame::new()
                .fill(ALERT_BG_HOVER)
                .stroke(Stroke::new(1.2, ALERT))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(12, 9))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        status_dot(ui, ALERT);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(
                                RichText::new("Conflicts")
                                    .font(ui_semibold(12.5))
                                    .color(ALERT),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(conflicts)
                                        .font(ui_regular(12.0))
                                        .color(TEXT),
                                )
                                .wrap(),
                            );
                        });
                    });
                });
        }

        if !preview.packages.is_empty() {
            ui.label(
                RichText::new(format!("ORDERED PACKAGES ({})", preview.packages.len()))
                    .font(mono_semibold(10.5))
                    .color(TEXT_MUTED),
            );
            egui::Frame::new()
                .fill(SURFACE)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .id_salt("fn64-mod-preview-packages")
                        .max_height(180.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            for (idx, pkg) in preview.packages.iter().enumerate() {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "{}. {}@{} - {} [{}]",
                                            idx + 1,
                                            pkg.id,
                                            pkg.version,
                                            pkg.summary,
                                            pkg.permissions
                                        ))
                                        .font(ui_regular(12.0))
                                        .color(TEXT_SECONDARY),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                });
        }

        let _ = form_disclosure(
            ui,
            "mod-preview-verification",
            "Verification & Policy Details",
            Some(preview.receipt_prefix),
            false,
            Some(&mut zone),
            |ui, _| {
                ui.label(
                    RichText::new(format!(
                        "Receipt {} / Sim policy {}",
                        preview.receipt_prefix, preview.sim_policy_prefix
                    ))
                    .font(mono_medium(11.5))
                    .color(TEXT_MUTED),
                );
            },
        );

        ui.add_space(4.0);
        let r = ui.available_rect_before_wrap();
        hline(ui, r, ui.cursor().top());
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
            let approve_label = if preview.already_approved {
                "Launch Approved Mod Profile"
            } else {
                "Approve & Launch Mod Profile"
            };
            let approve = form_primary_button(ui, approve_label);
            zone.register_with_rect(approve.id, approve.rect);
            if approve.clicked() {
                commands.push(CouchCommand::ApproveAndLaunchModProfile);
            }
            let unmod = form_secondary_button(ui, "Launch Unmodified");
            zone.register_with_rect(unmod.id, unmod.rect);
            if unmod.clicked() {
                commands.push(CouchCommand::LaunchUnmodifiedFromModPreview);
            }
            let cancel = form_secondary_button(ui, "Cancel");
            zone.register_with_rect(cancel.id, cancel.rect);
            if cancel.clicked() {
                commands.push(CouchCommand::DismissModProfilePreview);
            }
        });
    });
    focus.register_zone(zone);
}

#[allow(clippy::too_many_arguments)]
fn draw_game_settings_panel(
    ui: &mut Ui,
    settings: &GameSettingsModalState<'_>,
    title_buf: &mut String,
    genre_buf: &mut String,
    cheat_input: &mut String,
    advanced_open: &mut bool,
    focus: &mut FocusGraph,
    commands: &mut Vec<CouchCommand>,
) {
    let mut zone = FocusZone::new(FocusZoneId::HOME_SETTINGS);
    let game_id = settings.game_id.to_owned();
    card_frame().show(ui, |ui| {
        let avail_w = ui.available_width();
        ui.set_width(avail_w);
        ui.spacing_mut().item_spacing.y = 6.0;

        // Header row: truncated title left, "Back to Library" button right (zero collision).
        ui.horizontal(|ui| {
            ui.set_width(avail_w);
            let back_reserve = 148.0;
            let title_w = (avail_w - back_reserve).max(120.0);
            ui.allocate_ui_with_layout(
                Vec2::new(title_w, 36.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Saves & Game Settings - {}", settings.title))
                                .font(display_font(21.0))
                                .color(TEXT),
                        )
                        .truncate(),
                    );
                },
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let back = form_secondary_button(ui, "Back to Library");
                zone.register_with_rect(back.id, back.rect);
                if back.clicked() {
                    commands.push(CouchCommand::CloseGameSettings);
                }
            });
        });
        if let Some(notice) = settings.notice {
            ui.add_space(4.0);
            ui.label(RichText::new(notice).font(ui_regular(12.0)).color(READY));
        }

        ui.add_space(8.0);
        ui.label(
            RichText::new("TITLE & GENRE")
                .font(mono_semibold(10.5))
                .color(TEXT_MUTED),
        );
        if let Some(raw) = settings
            .raw_title
            .filter(|r| !r.is_empty() && *r != settings.title)
        {
            ui.label(
                RichText::new(format!("Original ROM title: {raw}"))
                    .font(mono_medium(11.0))
                    .color(TEXT_MUTED),
            );
        }
        let has_sha = settings.rom_sha256.is_some();
        let label_col_w = 56.0;
        let input_w = 260.0_f32.min((avail_w - label_col_w - 220.0).max(160.0));
        ui.add_enabled_ui(has_sha, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                let (lr, _) =
                    ui.allocate_exact_size(Vec2::new(label_col_w, FORM_INPUT_HEIGHT), Sense::hover());
                ui.painter().text(
                    lr.left_center(),
                    Align2::LEFT_CENTER,
                    "Title",
                    ui_medium(12.5),
                    TEXT_SECONDARY,
                );
                let title_id = form_text_input_id(ui, "game-settings-title");
                let title_out = form_text_input(
                    ui,
                    "game-settings-title",
                    title_buf,
                    FormTextInputOptions::default()
                        .with_placeholder("Custom display title")
                        .with_width(input_w)
                        .with_char_limit(TITLE_CHAR_LIMIT)
                        .with_enabled(has_sha)
                        .with_dpad_focused(focus.is_focused_visible(title_id)),
                    Some(&mut zone),
                );
                let save_btn = form_compact_button(ui, "Save Title", FORM_INPUT_HEIGHT, false);
                zone.register_enabled_with_rect(save_btn.id, has_sha, save_btn.rect);
                if title_out.submitted || save_btn.clicked() {
                    let trimmed = title_buf.trim();
                    commands.push(CouchCommand::SetGameTitle {
                        id: game_id.clone(),
                        title: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                    });
                }
                if settings.custom_title.is_some() {
                    let reset_btn =
                        form_compact_button(ui, "Reset Title", FORM_INPUT_HEIGHT, false);
                    zone.register_enabled_with_rect(reset_btn.id, has_sha, reset_btn.rect);
                    if reset_btn.clicked() {
                        commands.push(CouchCommand::SetGameTitle {
                            id: game_id.clone(),
                            title: None,
                        });
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                let (lr, _) =
                    ui.allocate_exact_size(Vec2::new(label_col_w, FORM_INPUT_HEIGHT), Sense::hover());
                ui.painter().text(
                    lr.left_center(),
                    Align2::LEFT_CENTER,
                    "Genre",
                    ui_medium(12.5),
                    TEXT_SECONDARY,
                );
                let genre_id = form_text_input_id(ui, "game-settings-genre");
                let genre_out = form_text_input(
                    ui,
                    "game-settings-genre",
                    genre_buf,
                    FormTextInputOptions::default()
                        .with_placeholder("Racing, Sports, Action...")
                        .with_width(input_w)
                        .with_char_limit(GENRE_CHAR_LIMIT)
                        .with_enabled(has_sha)
                        .with_dpad_focused(focus.is_focused_visible(genre_id)),
                    Some(&mut zone),
                );
                let save_btn = form_compact_button(ui, "Save Genre", FORM_INPUT_HEIGHT, false);
                zone.register_enabled_with_rect(save_btn.id, has_sha, save_btn.rect);
                if genre_out.submitted || save_btn.clicked() {
                    let trimmed = genre_buf.trim();
                    commands.push(CouchCommand::SetGameGenre {
                        id: game_id.clone(),
                        genre: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                    });
                }
                if settings.custom_genre.is_some() {
                    let reset_btn =
                        form_compact_button(ui, "Reset Genre", FORM_INPUT_HEIGHT, false);
                    zone.register_enabled_with_rect(reset_btn.id, has_sha, reset_btn.rect);
                    if reset_btn.clicked() {
                        commands.push(CouchCommand::SetGameGenre {
                            id: game_id.clone(),
                            genre: None,
                        });
                    }
                }
            });
        });

        ui.add_space(6.0);
        let r = ui.available_rect_before_wrap();
        hline(ui, r, ui.cursor().top());
        ui.add_space(6.0);
        ui.label(
            RichText::new("SAVE FILES")
                .font(mono_semibold(10.5))
                .color(TEXT_MUTED),
        );
        ui.label(
            RichText::new(settings.save_file_summary)
                .font(ui_regular(12.5))
                .color(TEXT_SECONDARY),
        );
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            let show_files = form_primary_button(ui, "Show Save Files");
            zone.register_with_rect(show_files.id, show_files.rect);
            if show_files.clicked() {
                commands.push(CouchCommand::ShowSaveFiles {
                    id: Some(game_id.clone()),
                });
            }
            let open_states = ui
                .add_enabled_ui(!settings.in_room, |ui| {
                    form_secondary_button(ui, "Open In-Game Save States")
                })
                .inner;
            zone.register_enabled_with_rect(open_states.id, !settings.in_room, open_states.rect);
            if open_states.clicked() {
                commands.push(CouchCommand::BootToSaveManager {
                    id: game_id.clone(),
                });
            }
        });

        ui.add_space(6.0);
        let r = ui.available_rect_before_wrap();
        hline(ui, r, ui.cursor().top());
        ui.add_space(6.0);
        ui.label(
            RichText::new("SAVE CHIP")
                .font(mono_semibold(10.5))
                .color(TEXT_MUTED),
        );
        if let Some(detected) = settings.detected_save_chip.filter(|s| !s.is_empty()) {
            ui.label(
                RichText::new(format!("Detected: {detected}"))
                    .font(ui_regular(12.0))
                    .color(TEXT_MUTED),
            );
        }
        let chip_choices: Vec<(SaveChipChoice, &str)> = SaveChipChoice::ALL
            .iter()
            .map(|&chip| (chip, chip.label()))
            .collect();
        if let Some(chip) = form_segmented(
            ui,
            "game-settings-save-chip",
            settings.save_chip,
            &chip_choices,
            FormSegmentedOptions::full_width()
                .with_height(32.0)
                .with_enabled(has_sha && !settings.in_room),
            Some(&mut zone),
        ) {
            commands.push(CouchCommand::SetGameSaveChip {
                id: Some(game_id.clone()),
                chip,
            });
        }
        if !has_sha {
            ui.label(
                RichText::new("Launch this game once or let library indexing finish to save per-game overrides.")
                    .font(ui_regular(11.5))
                    .color(TEXT_MUTED),
            );
        } else {
            ui.label(
                RichText::new("Leave on Auto unless a game cannot save with auto-detection.")
                    .font(ui_regular(11.5))
                    .color(TEXT_MUTED),
            );
        }

        if !settings.in_room {
            if let Some(cheats) = settings.cheats {
                ui.add_space(8.0);
                super::drawer::draw_offline_cheats_section(
                    ui,
                    Some(settings.game_id),
                    cheats,
                    cheat_input,
                    false,
                    commands,
                );
            }
        }

        ui.add_space(8.0);
        let r = ui.available_rect_before_wrap();
        hline(ui, r, ui.cursor().top());
        ui.add_space(6.0);
        let fallback_hint = match settings.native {
            NativeStatus::Declined => "Fallback",
            NativeStatus::Failed { .. } => "Failed",
            NativeStatus::Unavailable => "Needs Setup",
            NativeStatus::Ready => "Native AOT",
            NativeStatus::Compiling => "Compiling...",
            NativeStatus::Linking => "Linking...",
            NativeStatus::Queued
            | NativeStatus::Discovering
            | NativeStatus::TrialQueued
            | NativeStatus::Trying => "Preparing...",
            NativeStatus::InstantReady | NativeStatus::Untried => "Native AOT",
        };
        let adv_row = form_menu_row(
            ui,
            "game-settings-advanced-fallback",
            "Advanced / Compatibility Fallback",
            FormMenuRowOptions::default()
                .with_hint(Some(fallback_hint))
                .with_chevron(true),
            Some(&mut zone),
        );
        let just_expanded = if adv_row.activated {
            *advanced_open = !*advanced_open;
            *advanced_open
        } else {
            false
        };
        if *advanced_open {
            let panel_resp = egui::Frame::new()
                .fill(RAIL_CARD_BG)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 8.0;
                    match settings.native {
                        NativeStatus::Failed { reason } => {
                            ui.label(
                                RichText::new(format!("Native build failed: {reason}"))
                                    .font(ui_regular(12.0))
                                    .color(ALERT),
                            );
                        }
                        NativeStatus::Unavailable => {
                            let note = settings.engine_unavailable_note.unwrap_or(
                                "Native compiler is not installed on this machine; compatibility fallback is active.",
                            );
                            ui.label(
                                RichText::new(note)
                                    .font(ui_regular(12.0))
                                    .color(TEXT_SECONDARY),
                            );
                        }
                        _ => {
                            ui.label(
                                RichText::new(
                                    "Native AOT is the default for smooth gameplay. Only use Compatibility Fallback if this game cannot run natively.",
                                )
                                .font(ui_regular(12.0))
                                .color(TEXT_MUTED),
                            );
                        }
                    }
                    if matches!(settings.native, NativeStatus::Ready | NativeStatus::Declined) {
                        let use_fallback = matches!(settings.native, NativeStatus::Declined);
                        if let Some(next) = form_toggle_row(
                            ui,
                            "game-settings-use-fallback",
                            "Use Compatibility Fallback",
                            use_fallback,
                            FormToggleOptions::default()
                                .with_subtitle(Some(
                                    "Run this game on the slower dynamic engine instead of Native AOT.",
                                ))
                                .with_fill(Some(SURFACE)),
                            Some(&mut zone),
                        ) {
                            commands.push(CouchCommand::ChooseEngine {
                                id: game_id.clone(),
                                mode: if next {
                                    EngineMode::InstantPlay
                                } else {
                                    EngineMode::LocalNativeAot
                                },
                            });
                        }
                    }
                    if !settings.in_room
                        && !matches!(
                            settings.native,
                            NativeStatus::Ready | NativeStatus::Declined | NativeStatus::Unavailable
                        )
                    {
                        ui.horizontal_wrapped(|ui| {
                            let launch_btn =
                                form_secondary_button(ui, "Launch Compatibility Fallback Once");
                            zone.register_with_rect(launch_btn.id, launch_btn.rect);
                            if launch_btn.clicked() {
                                commands.push(CouchCommand::PlayDynamic {
                                    id: game_id.clone(),
                                });
                            }
                        });
                    }
                });
            if just_expanded {
                panel_resp.response.scroll_to_me(Some(egui::Align::BOTTOM));
            }
        }
    });
    focus.register_zone(zone);
}

fn format_build_elapsed(elapsed: std::time::Duration) -> String {
    let total_secs = elapsed.as_secs();
    format!("{}:{:02}", total_secs / 60, total_secs % 60)
}

fn draw_launch(
    ui: &mut Ui,
    launch: &LaunchCard<'_>,
    launch_focus_stage: &mut Option<bool>,
    focus: &mut FocusGraph,
    commands: &mut Vec<CouchCommand>,
) {
    let mut zone = FocusZone::new(FocusZoneId::HOME_LAUNCH);
    let mut initial_focus = None;
    let is_stopped = matches!(launch.stage, LaunchStage::Stopped { .. });
    let stage_changed = *launch_focus_stage != Some(is_stopped);
    *launch_focus_stage = Some(is_stopped);
    let size = (ui.available_width() * 0.058).clamp(28.0, 68.0);
    ui.add_space((ui.available_height() * 0.24).clamp(12.0, 220.0));
    ui.vertical_centered(|ui| {
        ui.add(
            egui::Label::new(
                RichText::new(launch.title)
                    .font(display_font(size))
                    .color(TEXT),
            )
            .truncate(),
        );
        ui.add_space(18.0);
        match launch.stage {
            LaunchStage::Building { step, elapsed } => {
                let status = match step {
                    NativeStatus::Queued | NativeStatus::Discovering => "Preparing...",
                    NativeStatus::Compiling => "Compiling...",
                    NativeStatus::Linking => "Linking...",
                    NativeStatus::TrialQueued | NativeStatus::Trying => "Verifying game...",
                    _ => "Preparing...",
                };
                let (track, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width().min(360.0), 4.0),
                    Sense::hover(),
                );
                ui.painter().rect_filled(track, 2, RAISED);
                let phase = ui.input(|i| (i.time * 2.0).sin() as f32);
                let center = track.center() + Vec2::new(phase * track.width() * 0.35, 0.0);
                let bar =
                    Rect::from_center_size(center, Vec2::new(track.width() * 0.3, track.height()));
                ui.painter().rect_filled(bar, 2, CTA_BG);
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(33));
                ui.add_space(12.0);
                ui.label(RichText::new(status).font(ui_medium(16.0)).color(TEXT));
                ui.label(
                    RichText::new(format!("Elapsed {}", format_build_elapsed(elapsed)))
                        .font(mono_medium(12.5))
                        .color(TEXT_MUTED),
                );
                ui.label(
                    RichText::new("Getting this game ready. Only happens once.")
                        .font(ui_regular(13.0))
                        .color(TEXT_SECONDARY),
                );
            }
            LaunchStage::Stopped { reason } => {
                ui.label(
                    RichText::new("Native build could not finish for this game.").color(ALERT),
                );
                ui.label(
                    RichText::new("Try again or play in compatibility mode.")
                        .font(ui_regular(13.0))
                        .color(TEXT_SECONDARY),
                );
                ui.collapsing("Details", |ui| {
                    ui.label(reason);
                });
            }
        }
        ui.add_space(16.0);
        match launch.stage {
            LaunchStage::Building { .. } => {
                let cancel = secondary_button(ui, "Cancel");
                paint_focus_ring(ui, &cancel);
                zone.register_with_rect(cancel.id, cancel.rect);
                initial_focus = Some(cancel.id);
                if cancel.clicked() {
                    commands.push(CouchCommand::CancelLaunch);
                }
            }
            LaunchStage::Stopped { .. } => {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                    let back = secondary_button(ui, "Back");
                    paint_focus_ring(ui, &back);
                    zone.register_with_rect(back.id, back.rect);
                    if back.clicked() {
                        commands.push(CouchCommand::CancelLaunch);
                    }
                    let retry = primary_button(ui, "Try Again");
                    paint_focus_ring(ui, &retry);
                    zone.register_with_rect(retry.id, retry.rect);
                    initial_focus = Some(retry.id);
                    if stage_changed {
                        retry.request_focus();
                    }
                    if retry.clicked() {
                        commands.push(CouchCommand::RetryLaunch);
                    }
                    let compat = secondary_button(ui, "Play in compatibility mode");
                    paint_focus_ring(ui, &compat);
                    zone.register_with_rect(compat.id, compat.rect);
                    if compat.clicked() {
                        commands.push(CouchCommand::PlayOnDynamic);
                    }
                });
            }
        }
    });
    if let Some(id) = initial_focus {
        zone = zone.with_initial_focus(id);
    }
    focus.register_zone(zone);
}

fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB)
    } else if bytes as f64 >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn draw_build_queue_card(
    ui: &mut Ui,
    queue: &BuildQueueUi<'_>,
    compact: bool,
    show_close: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut close_clicked = false;
    let margin = if compact { 12i8 } else { 16i8 };
    card_frame()
        .fill(RAIL_CARD_BG)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .inner_margin(egui::Margin::same(margin))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = if compact { 8.0 } else { 10.0 };

            // Header: live count + core budget, Concurrency (Auto / 1 / 2), Cancel All, Close.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                ui.label(
                    RichText::new("Build Queue")
                        .font(display_font(if compact { 16.5 } else { 19.0 }))
                        .color(TEXT),
                );
                status_dot(ui, if queue.has_items() { BUILDING } else { TEXT_MUTED });
                ui.label(
                    RichText::new(queue.header_summary())
                        .font(ui_semibold(if compact { 12.0 } else { 13.0 }))
                        .color(if queue.has_items() { TEXT } else { TEXT_MUTED }),
                );
                if queue.effective_slots > 0 && queue.per_slot_core_budget > 0 {
                    paint_meta_dot(ui);
                    let slot_word = if queue.effective_slots == 1 {
                        "slot"
                    } else {
                        "slots"
                    };
                    let budget_text = format!(
                        "{} {slot_word} \u{00B7} {} jobs/build",
                        queue.effective_slots, queue.per_slot_core_budget
                    );
                    ui.label(
                        RichText::new(budget_text)
                            .font(mono_medium(if compact { 10.5 } else { 11.5 }))
                            .color(TEXT_MUTED),
                    );
                }
            });

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                ui.label(
                    RichText::new("Concurrency")
                        .font(ui_medium(if compact { 11.5 } else { 12.5 }))
                        .color(TEXT_SECONDARY),
                );
                let choices: [(BuildConcurrency, &str); 3] = [
                    (BuildConcurrency::Auto, "Auto"),
                    (BuildConcurrency::One, "1"),
                    (BuildConcurrency::Two, "2"),
                ];
                if let Some(next) = form_segmented(
                    ui,
                    if show_close {
                        "build-queue-drawer-concurrency"
                    } else {
                        "build-queue-inline-concurrency"
                    },
                    queue.concurrency,
                    &choices,
                    FormSegmentedOptions {
                        height: 32.0,
                        ..FormSegmentedOptions::inline()
                    },
                    Some(zone),
                ) {
                    commands.push(CouchCommand::SetBuildConcurrency(next));
                }

                let cancel_all_enabled = queue.has_cancellable_items();
                let cancel_all = form_compact_button_enabled(
                    ui,
                    "Cancel All",
                    32.0,
                    true,
                    cancel_all_enabled,
                );
                zone.register_enabled_with_rect(cancel_all.id, cancel_all_enabled, cancel_all.rect);
                if cancel_all.clicked() {
                    commands.push(CouchCommand::CancelAllNativeBuilds);
                }

                if show_close {
                    let close_btn = form_compact_button_enabled(ui, "Close", 32.0, false, true);
                    zone.register_with_rect(close_btn.id, close_btn.rect);
                    if close_btn.clicked() {
                        close_clicked = true;
                    }
                }
            });

            if !queue.has_items() {
                ui.add_space(2.0);
                ui.label(
                    RichText::new("No native builds are active or queued right now.")
                        .font(ui_regular(12.5))
                        .color(TEXT_MUTED),
                );
                return;
            }

            // Section 1: Active Now (top section).
            if !queue.active.is_empty() {
                ui.add_space(2.0);
                ui.label(
                    RichText::new("ACTIVE NOW")
                        .font(mono_semibold(if compact { 10.0 } else { 10.5 }))
                        .color(TEXT_MUTED),
                );
                for item in queue.active {
                    ui.push_id(("bq-active", item.id), |ui| {
                        egui::Frame::new()
                            .fill(SURFACE)
                            .stroke(Stroke::new(1.0, HAIRLINE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.spacing_mut().item_spacing.y = 6.0;

                                let row_w = ui.available_width();
                                let right_reserve = 148.0_f32;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    ui.allocate_ui_with_layout(
                                        Vec2::new((row_w - right_reserve).max(120.0), 32.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(item.title)
                                                        .font(ui_semibold(if compact {
                                                            12.5
                                                        } else {
                                                            13.5
                                                        }))
                                                        .color(TEXT),
                                                )
                                                .truncate(),
                                            );
                                            status_dot(ui, BUILDING);
                                            ui.label(
                                                RichText::new(item.stage.label())
                                                    .font(ui_medium(if compact {
                                                        11.5
                                                    } else {
                                                        12.0
                                                    }))
                                                    .color(TEXT_SECONDARY),
                                            );
                                        },
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            let cancel = form_compact_button_enabled(
                                                ui, "Cancel", 32.0, true, true,
                                            );
                                            zone.register_with_rect(cancel.id, cancel.rect);
                                            if cancel.clicked() {
                                                commands.push(CouchCommand::StopNative {
                                                    id: item.id.to_owned(),
                                                });
                                            }
                                            ui.label(
                                                RichText::new(format_build_elapsed(item.elapsed))
                                                    .font(mono_medium(11.5))
                                                    .color(TEXT_MUTED),
                                            );
                                        },
                                    );
                                });

                                build_progress_bar(ui, item.progress_percent, 8.0);

                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                    ui.label(
                                        RichText::new(format!("{}%", item.progress_percent))
                                            .font(mono_medium(11.0))
                                            .color(TEXT_SECONDARY),
                                    );
                                    if item.compiler_jobs > 0 {
                                        paint_meta_dot(ui);
                                        ui.label(
                                            RichText::new(format!("{} jobs", item.compiler_jobs))
                                                .font(mono_medium(11.0))
                                                .color(TEXT_MUTED),
                                        );
                                    }
                                    if item.foreground {
                                        paint_meta_dot(ui);
                                        ui.label(
                                            RichText::new("Priority launch")
                                                .font(mono_medium(11.0))
                                                .color(BUILDING),
                                        );
                                    }
                                });
                            });
                    });
                }
            }

            // Section 2: Up Next (ordered top-down list).
            if !queue.waiting.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("UP NEXT ({})", queue.waiting.len()))
                        .font(mono_semibold(if compact { 10.0 } else { 10.5 }))
                        .color(TEXT_MUTED),
                );
                let total_waiting = queue.waiting.len();
                for (idx, item) in queue.waiting.iter().enumerate() {
                    let can_move_up = item.can_reorder
                        && idx > 0
                        && queue.waiting[idx - 1].can_reorder;
                    let can_move_down = item.can_reorder && idx + 1 < total_waiting;
                    ui.push_id(("bq-waiting", item.id), |ui| {
                        egui::Frame::new()
                            .fill(SURFACE)
                            .stroke(Stroke::new(1.0, HAIRLINE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                let row_w = ui.available_width();
                                let render_actions =
                                    |ui: &mut Ui, zone: &mut FocusZone, cmds: &mut Vec<CouchCommand>| {
                                        let top_btn = form_compact_button_enabled(
                                            ui,
                                            "Top",
                                            32.0,
                                            false,
                                            can_move_up,
                                        );
                                        zone.register_enabled_with_rect(
                                            top_btn.id,
                                            can_move_up,
                                            top_btn.rect,
                                        );
                                        if top_btn.clicked() {
                                            cmds.push(CouchCommand::BuildQueueMoveTop {
                                                id: item.id.to_owned(),
                                            });
                                        }

                                        let up_btn = form_compact_button_enabled(
                                            ui,
                                            "Up",
                                            32.0,
                                            false,
                                            can_move_up,
                                        );
                                        zone.register_enabled_with_rect(
                                            up_btn.id,
                                            can_move_up,
                                            up_btn.rect,
                                        );
                                        if up_btn.clicked() {
                                            cmds.push(CouchCommand::BuildQueueMoveUp {
                                                id: item.id.to_owned(),
                                            });
                                        }

                                        let down_btn = form_compact_button_enabled(
                                            ui,
                                            "Down",
                                            32.0,
                                            false,
                                            can_move_down,
                                        );
                                        zone.register_enabled_with_rect(
                                            down_btn.id,
                                            can_move_down,
                                            down_btn.rect,
                                        );
                                        if down_btn.clicked() {
                                            cmds.push(CouchCommand::BuildQueueMoveDown {
                                                id: item.id.to_owned(),
                                            });
                                        }

                                        let remove_btn = form_compact_button_enabled(
                                            ui, "Remove", 32.0, true, true,
                                        );
                                        zone.register_with_rect(remove_btn.id, remove_btn.rect);
                                        if remove_btn.clicked() {
                                            cmds.push(CouchCommand::StopNative {
                                                id: item.id.to_owned(),
                                            });
                                        }
                                    };

                                if row_w >= 470.0 {
                                    let actions_reserve = 256.0_f32;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        ui.allocate_ui_with_layout(
                                            Vec2::new((row_w - actions_reserve).max(150.0), 32.0),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 8.0;
                                                ui.label(
                                                    RichText::new(format!("#{}", item.position))
                                                        .font(mono_semibold(11.5))
                                                        .color(TEXT_MUTED),
                                                );
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(item.title)
                                                            .font(ui_medium(if compact {
                                                                12.5
                                                            } else {
                                                                13.0
                                                            }))
                                                            .color(TEXT),
                                                    )
                                                    .truncate(),
                                                );
                                                if !item.work_label.is_empty()
                                                    && item.work_label != "Build"
                                                {
                                                    ui.label(
                                                        RichText::new(item.work_label)
                                                            .font(mono_medium(10.5))
                                                            .color(TEXT_MUTED),
                                                    );
                                                }
                                            },
                                        );
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(actions_reserve - 6.0, 32.0),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                render_actions(ui, zone, commands);
                                            },
                                        );
                                    });
                                } else {
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        ui.label(
                                            RichText::new(format!("#{}", item.position))
                                                .font(mono_semibold(11.5))
                                                .color(TEXT_MUTED),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(item.title)
                                                    .font(ui_medium(12.5))
                                                    .color(TEXT),
                                            )
                                            .truncate(),
                                        );
                                    });
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        render_actions(ui, zone, commands);
                                    });
                                }
                            });
                    });
                }
            }
        });
    close_clicked
}

fn draw_build_center(
    ui: &mut Ui,
    center: &BuildCenterUi<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    card_frame()
        .fill(RAIL_CARD_BG)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Native Build Center")
                        .font(ui_semibold(14.5))
                        .color(TEXT),
                );
                status_dot(ui, if center.engine_ready { READY } else { BUILDING });
                ui.label(
                    RichText::new(center.engine_requirement)
                        .font(ui_regular(12.0))
                        .color(TEXT_SECONDARY),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let cache_text = format!(
                    "Cache footprint: {} across {} private build(s) (never auto-deleted)",
                    format_bytes(center.cache_total_bytes),
                    center.cache_entry_count
                );
                ui.label(
                    RichText::new(cache_text)
                        .font(mono_medium(11.0))
                        .color(TEXT_MUTED),
                );
                paint_meta_dot(ui);
                ui.label(
                    RichText::new(center.play_state_label)
                        .font(mono_medium(11.0))
                        .color(TEXT_MUTED),
                );
            });
            if let Some(setup) = center.native_setup {
                ui.add_space(4.0);
                draw_native_setup_card(ui, setup, zone, commands);
            }
            if center.rows.is_empty() {
                ui.label(
                    RichText::new("No games in the native build queue yet.")
                        .font(ui_regular(12.0))
                        .color(TEXT_MUTED),
                );
                return;
            }
            ui.add_space(4.0);
            for row in center.rows {
                egui::Frame::new()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0, HAIRLINE))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(12, 9))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 5.0;

                        // Line 1: Title + status dot right beside it | compact 28 pt action buttons right.
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                RichText::new(row.title)
                                    .font(ui_semibold(13.0))
                                    .color(TEXT),
                            );
                            native_status(ui, row.status, false);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if row.can_stop {
                                        let stop =
                                            form_compact_button(ui, STOP_NATIVE, 28.0, true);
                                        zone.register_with_rect(stop.id, stop.rect);
                                        if stop.clicked() {
                                            commands.push(CouchCommand::StopNative {
                                                id: row.id.to_owned(),
                                            });
                                        }
                                    }
                                    if row.can_retry {
                                        let retry = form_compact_button(ui, "Retry", 28.0, false);
                                        zone.register_with_rect(retry.id, retry.rect);
                                        if retry.clicked() {
                                            commands.push(CouchCommand::RetryNativeBuild {
                                                id: row.id.to_owned(),
                                            });
                                        }
                                    }
                                },
                            );
                        });

                        // Line 2: Muted mono telemetry separated by vector dots.
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            if let Some(pace) = row.pace_label {
                                ui.label(
                                    RichText::new(format!("{} / {pace}", row.work_label))
                                        .font(mono_medium(11.0))
                                        .color(TEXT_MUTED),
                                );
                                paint_meta_dot(ui);
                            }
                            let (trial_text, trial_color) = match row.trial {
                                BuildTrialUi::NotTested => {
                                    ("Trial: pending".to_owned(), TEXT_MUTED)
                                }
                                BuildTrialUi::Passed {
                                    fields,
                                    flat: false,
                                } => (format!("Trial: passed ({fields} fields)"), READY),
                                BuildTrialUi::Passed { fields, flat: true } => {
                                    (format!("Trial: passed flat ({fields} fields)"), READY)
                                }
                                BuildTrialUi::Undecided {
                                    attempts,
                                    max_attempts,
                                } => (
                                    format!("Trial: undecided ({attempts}/{max_attempts})"),
                                    TEXT_SECONDARY,
                                ),
                                BuildTrialUi::Refused { reason, attempts } => {
                                    (format!("Trial refused ({attempts}): {reason}"), ALERT)
                                }
                            };
                            ui.label(
                                RichText::new(trial_text)
                                    .font(mono_medium(11.0))
                                    .color(trial_color),
                            );
                            paint_meta_dot(ui);
                            ui.label(
                                RichText::new(format!("Input {}", row.time_to_input_label))
                                    .font(mono_medium(11.0))
                                    .color(TEXT_MUTED),
                            );
                            paint_meta_dot(ui);
                            ui.label(
                                RichText::new(format!("Native {}", row.native_readiness_label))
                                    .font(mono_medium(11.0))
                                    .color(TEXT_MUTED),
                            );
                            paint_meta_dot(ui);
                            ui.label(
                                RichText::new(format_bytes(row.cache_bytes))
                                    .font(mono_medium(11.0))
                                    .color(TEXT_MUTED),
                            );
                        });

                        if let Some(reason) = row.failure_reason {
                            ui.label(
                                RichText::new(format!("Failure: {reason}"))
                                    .font(ui_regular(11.5))
                                    .color(ALERT),
                            );
                        }
                    });
            }
        });
}

fn draw_native_setup_card(
    ui: &mut Ui,
    setup: NativeSetupUi<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let (dot_color, border_color) = match setup.state {
        NativeSetupState::Ready => (READY, HAIRLINE),
        NativeSetupState::NeedsInstall { .. }
        | NativeSetupState::NeedsAppleClt { .. }
        | NativeSetupState::Installing { .. } => (BUILDING, HAIRLINE_STRONG),
        NativeSetupState::ManualRequired { .. } => (TEXT_MUTED, HAIRLINE),
        NativeSetupState::Failed { .. } => (ALERT, ALERT.gamma_multiply(0.55)),
    };

    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, border_color))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(7.0, 4.0);
                status_dot(ui, dot_color);
                ui.label(
                    RichText::new(setup.summary)
                        .font(ui_semibold(13.0))
                        .color(TEXT),
                );
            });

            if let Some(detail) = setup.detail {
                ui.label(
                    RichText::new(detail)
                        .font(ui_regular(11.5))
                        .color(TEXT_SECONDARY),
                );
            }

            match setup.state {
                NativeSetupState::Ready => {}
                NativeSetupState::NeedsInstall {
                    action_label,
                    download_bytes,
                } => {
                    ui.add_space(2.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(10.0, 6.0);
                        let enable = form_primary_button(ui, action_label);
                        zone.register_with_rect(enable.id, enable.rect);
                        if enable.clicked() {
                            commands.push(CouchCommand::StartNativeSpeedInstall);
                        }
                        if download_bytes > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "Est. download: {}",
                                    format_bytes(download_bytes)
                                ))
                                .font(mono_medium(11.0))
                                .color(TEXT_MUTED),
                            );
                        }
                    });
                }
                NativeSetupState::NeedsAppleClt {
                    action_label,
                    recheck_label,
                } => {
                    ui.add_space(2.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                        let install = form_primary_button(ui, action_label);
                        zone.register_with_rect(install.id, install.rect);
                        if install.clicked() {
                            commands.push(CouchCommand::InstallAppleCommandLineTools);
                        }
                        let recheck = form_secondary_button(ui, recheck_label);
                        zone.register_with_rect(recheck.id, recheck.rect);
                        if recheck.clicked() {
                            commands.push(CouchCommand::RecheckNativeSetup);
                        }
                    });
                }
                NativeSetupState::ManualRequired { command_hint } => {
                    if let Some(cmd) = command_hint {
                        egui::Frame::new()
                            .fill(RAIL_CARD_BG)
                            .stroke(Stroke::new(1.0, HAIRLINE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(8, 5))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(cmd)
                                        .font(mono_medium(11.0))
                                        .color(TEXT_SECONDARY),
                                );
                            });
                    }
                    let recheck = form_secondary_button(ui, "Re-check Setup");
                    zone.register_with_rect(recheck.id, recheck.rect);
                    if recheck.clicked() {
                        commands.push(CouchCommand::RecheckNativeSetup);
                    }
                }
                NativeSetupState::Installing {
                    phase_label,
                    received_bytes,
                    total_bytes,
                    step_index,
                    step_count,
                    cancelling,
                } => {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                        ui.label(
                            RichText::new(if cancelling { "Cancelling..." } else { phase_label })
                                .font(ui_medium(12.5))
                                .color(TEXT),
                        );
                        if step_count > 1 && !cancelling {
                            paint_meta_dot(ui);
                            ui.label(
                                RichText::new(format!("Step {step_index}/{step_count}"))
                                    .font(mono_medium(11.0))
                                    .color(TEXT_MUTED),
                            );
                        }
                        if total_bytes > 0 && !cancelling {
                            let pct = ((received_bytes as f64 / total_bytes as f64) * 100.0)
                                .clamp(0.0, 100.0)
                                .round() as u32;
                            paint_meta_dot(ui);
                            ui.label(
                                RichText::new(format!(
                                    "{pct}% ({} / {})",
                                    format_bytes(received_bytes),
                                    format_bytes(total_bytes)
                                ))
                                .font(mono_medium(11.0))
                                .color(TEXT_SECONDARY),
                            );
                        }
                    });

                    let bar_w = ui.available_width().max(80.0);
                    let (bar, _) = ui.allocate_exact_size(Vec2::new(bar_w, 4.0), Sense::hover());
                    ui.painter().rect_filled(bar, CornerRadius::same(2), RAISED);
                    let frac = if total_bytes > 0 {
                        (received_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0)
                    } else {
                        0.3
                    };
                    if frac > 0.0 {
                        ui.painter().rect_filled(
                            Rect::from_min_size(bar.min, Vec2::new(bar.width() * frac, bar.height())),
                            CornerRadius::same(2),
                            BUILDING,
                        );
                    }

                    ui.add_space(2.0);
                    let cancel = ui
                        .add_enabled_ui(!cancelling, |ui| {
                            form_secondary_button(
                                ui,
                                if cancelling { "Cancelling..." } else { "Cancel" },
                            )
                        })
                        .inner;
                    zone.register_enabled_with_rect(cancel.id, !cancelling, cancel.rect);
                    if !cancelling && cancel.clicked() {
                        commands.push(CouchCommand::CancelNativeSpeedInstall);
                    }
                }
                NativeSetupState::Failed {
                    error,
                    retry_label,
                    retry_launches_clt,
                } => {
                    ui.label(
                        RichText::new(error)
                            .font(ui_regular(12.0))
                            .color(ALERT),
                    );
                    ui.add_space(2.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                        let retry = form_primary_button(ui, retry_label);
                        zone.register_with_rect(retry.id, retry.rect);
                        if retry.clicked() {
                            commands.push(if retry_launches_clt {
                                CouchCommand::InstallAppleCommandLineTools
                            } else {
                                CouchCommand::StartNativeSpeedInstall
                            });
                        }
                        let recheck = form_secondary_button(ui, "Re-check");
                        zone.register_with_rect(recheck.id, recheck.rect);
                        if recheck.clicked() {
                            commands.push(CouchCommand::RecheckNativeSetup);
                        }
                    });
                }
            }
        });
}

fn draw_drop_prompt(
    ui: &mut Ui,
    size: Vec2,
    hovering_file: bool,
    commands: &mut Vec<CouchCommand>,
) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    drop_zone(ui, rect, hovering_file);
    let inner = Rect::from_center_size(
        rect.center(),
        Vec2::new(
            (rect.width() - 24.0).max(80.0),
            116.0_f32.min(rect.height()),
        ),
    );
    let mut content = child_at(ui, inner);
    content.vertical_centered(|ui| {
        let title = if hovering_file {
            "Release to add"
        } else {
            "Drop ROMs or a folder here"
        };
        ui.label(RichText::new(title).font(display_font(19.0)).color(TEXT));
        ui.label(
            RichText::new(".z64  .n64  .v64  .zip")
                .font(mono_medium(12.0))
                .color(TEXT_MUTED),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let total_w = 340.0;
            ui.add_space(((ui.available_width() - total_w) * 0.5).max(0.0));
            if secondary_button(ui, "Open ROM...").clicked() {
                commands.push(CouchCommand::OpenRomDialog);
            }
            if primary_button(ui, "Try Free Open-Source Games").clicked() {
                commands.push(CouchCommand::OpenFreeGames);
            }
        });
    });
}

/// Recognize a bare 6-char room code or explicit fn64 invite URL pasted
/// anywhere on the Online tab (`Ctrl/Cmd+V` auto-submit).
pub(super) fn recognized_invite_paste(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > JOIN_CHAR_LIMIT {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://fn64.app/join/")
        || lower.starts_with("fn64://join/")
        || lower.starts_with("fn64://room/")
    {
        return Some(trimmed.to_owned());
    }
    if trimmed.len() == 6
        && trimmed.bytes().all(|b| {
            let up = b.to_ascii_uppercase();
            matches!(up, b'2'..=b'9' | b'A'..=b'H' | b'J'..=b'N' | b'P'..=b'Z')
        })
    {
        return Some(trimmed.to_ascii_uppercase());
    }
    None
}

fn relay_display_host(relay_url: &str) -> &str {
    let raw = if relay_url.trim().is_empty() {
        PRODUCTION_RELAY_URL
    } else {
        relay_url.trim()
    };
    let rest = raw
        .strip_prefix("wss://")
        .or_else(|| raw.strip_prefix("ws://"))
        .or_else(|| raw.strip_prefix("https://"))
        .or_else(|| raw.strip_prefix("http://"))
        .unwrap_or(raw);
    rest.split('/').next().unwrap_or(rest)
}

fn matches_lobby_filter(room: &OpenRoomItem<'_>, filter: OnlineLobbyFilter) -> bool {
    match filter {
        OnlineLobbyFilter::AllRooms => true,
        OnlineLobbyFilter::MatchingRoms => {
            room.library_match || room.status == OpenRoomStatus::Joinable
        }
        OnlineLobbyFilter::OpenSlots => {
            !room.in_match
                && room.status != OpenRoomStatus::InMatch
                && room.status != OpenRoomStatus::Full
                && room.seated_count < room.max_seats
        }
    }
}

fn paint_dot_sep_lobby(
    painter: &egui::Painter,
    anchor: Pos2,
    align: Align2,
    parts: &[String],
    font: egui::FontId,
    color: Color32,
) -> f32 {
    if parts.is_empty() {
        return 0.0;
    }
    let galleys: Vec<_> = parts
        .iter()
        .map(|p| painter.layout_no_wrap(p.clone(), font.clone(), color))
        .collect();
    let gap = 12.0;
    let total_w: f32 = galleys.iter().map(|g| g.size().x).sum::<f32>()
        + gap * (galleys.len().saturating_sub(1) as f32);
    let max_h = galleys.iter().map(|g| g.size().y).fold(0.0f32, f32::max);
    let start_x = match align.x() {
        egui::Align::Min => anchor.x,
        egui::Align::Center => anchor.x - total_w * 0.5,
        egui::Align::Max => anchor.x - total_w,
    };
    let cy = match align.y() {
        egui::Align::Min => anchor.y + max_h * 0.5,
        egui::Align::Center => anchor.y,
        egui::Align::Max => anchor.y - max_h * 0.5,
    };
    let mut x = start_x;
    for (idx, g) in galleys.into_iter().enumerate() {
        let w = g.size().x;
        let h = g.size().y;
        painter.galley(Pos2::new(x, cy - h * 0.5), g, color);
        x += w;
        if idx + 1 < parts.len() {
            painter.circle_filled(Pos2::new(x + gap * 0.5, cy), 1.3, color);
            x += gap;
        }
    }
    total_w
}

fn draw_multiplayer(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    compact: bool,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    if let Some(room) = &snapshot.room {
        if std::mem::take(&mut state.pending_toggle_peer_options) {
            state.staging.toggle_selected_peer_options(room);
        }
        if std::mem::take(&mut state.pending_cycle_quick_chat) {
            state.staging.cycle_quick_phrase();
        }
        if std::mem::take(&mut state.pending_send_quick_chat) && !room.muted_by_host() {
            commands.push(CouchCommand::SendChat(
                state.staging.selected_quick_phrase().to_owned(),
            ));
        }
        let lobby = draw_lobby(
            ui,
            room,
            snapshot.chat,
            &mut state.chat_input,
            &mut state.staging,
            &mut state.cover_cache,
            snapshot.glyph_set,
            snapshot.ptt_key_label,
            &mut state.focus,
            commands,
        );
        if lobby.switch_to_library {
            state.tab = HomeTab::Library;
        }
        return lobby.ptt_held;
    }

    let mut mp_zone = FocusZone::new(FocusZoneId::HOME_MULTIPLAYER);
    if state.relay_url.is_empty() && !snapshot.relay_url.is_empty() {
        state.relay_url = snapshot.relay_url.to_owned();
        state.last_committed_relay_url = snapshot.relay_url.trim().to_owned();
    }

    // Paste-anywhere auto-submit on the Online tab when no text field owns focus.
    if !ui.ctx().text_edit_focused() {
        let pasted = ui.input(|i| {
            i.events.iter().find_map(|ev| match ev {
                egui::Event::Paste(text) => Some(text.clone()),
                _ => None,
            })
        });
        if let Some(raw) = pasted {
            if let Some(recognized) = recognized_invite_paste(&raw) {
                state.join_code = recognized.clone();
                commands.push(CouchCommand::JoinRoom { code: recognized });
            }
        }
    }

    // 1. Top Action Row: Filter pills left | Inline code/invite bar + prominent Create Room right.
    // Below 720 pt logical width, wrap gracefully onto two rows so nothing clips off the right edge.
    let wrap_lobby_bar = ui.available_width() < LOBBY_WRAP_THRESHOLD;
    let create_h = if compact { 34.0 } else { 36.0 };
    let default_relay = if snapshot.relay_url.trim().is_empty() {
        PRODUCTION_RELAY_URL
    } else {
        snapshot.relay_url.trim()
    };
    let inline_preview = parse_preview(&state.join_code, default_relay);
    let inline_error = preview_error_message(&inline_preview);
    let inline_valid = matches!(inline_preview, PreviewResult::Valid(_));

    let mut draw_inline_join_bar = |ui: &mut Ui, field_w: f32, mp_zone: &mut FocusZone| {
        let code_trimmed = state.join_code.trim().to_owned();
        let can_join = inline_valid && !code_trimmed.is_empty();
        let mut submit_inline = false;
        let field_id = ui.make_persistent_id("fn64-online-inline-join");
        let dpad_focused = state.focus.is_focused_visible(field_id);
        let mut field_focused = false;
        let outer = egui::Frame::new()
            .fill(Color32::from_rgb(0x11, 0x15, 0x1E))
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(9))
            .inner_margin(egui::Margin::symmetric(5, 3))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (btn_fill, btn_stroke, btn_ink) = if can_join {
                        (CTA_BG, Stroke::NONE, CTA_FG)
                    } else {
                        (
                            SURFACE_ELEVATED,
                            Stroke::new(1.0, HAIRLINE_STRONG),
                            TEXT_SECONDARY.gamma_multiply(0.75),
                        )
                    };
                    let join_btn = ui.add_enabled(
                        can_join,
                        egui::Button::new(
                            RichText::new("Join")
                                .font(ui_semibold(if compact { 11.5 } else { 12.5 }))
                                .color(btn_ink),
                        )
                        .fill(btn_fill)
                        .stroke(btn_stroke)
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(54.0, 32.0)),
                    );
                    paint_focus_ring_with_radius(ui, &join_btn, 7);
                    mp_zone.register_enabled_with_rect(join_btn.id, can_join, join_btn.rect);
                    if join_btn.clicked() {
                        submit_inline = true;
                    }

                    let field = ui.add(
                        egui::TextEdit::singleline(&mut state.join_code)
                            .id(field_id)
                            .layouter(&mut invite_layout)
                            .hint_text("Enter code or paste invite link...")
                            .frame(egui::Frame::NONE)
                            .margin(egui::Margin::symmetric(8, 5))
                            .desired_width(field_w)
                            .char_limit(JOIN_CHAR_LIMIT),
                    );
                    field_focused = field.has_focus();
                    mp_zone.register_text_edit_with_rect(field.id, true, field.rect);
                    if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        submit_inline = true;
                    }
                });
            });
        let bar_rect = outer.response.rect;
        let bar_stroke = if inline_error.is_some() {
            Stroke::new(1.5, ALERT)
        } else if field_focused || dpad_focused {
            Stroke::new(1.5, FOCUS_RING)
        } else {
            Stroke::new(1.0, HAIRLINE_STRONG)
        };
        ui.painter().rect_stroke(
            bar_rect,
            CornerRadius::same(9),
            bar_stroke,
            StrokeKind::Inside,
        );
        if submit_inline && can_join {
            commands.push(CouchCommand::JoinRoom { code: code_trimmed });
        }
    };

    if wrap_lobby_bar {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            for filter in OnlineLobbyFilter::ALL {
                let active = state.lobby_filter == filter;
                let pill = library_filter_pill(ui, filter.label(), active, compact);
                mp_zone.register(pill.id);
                if pill.clicked() {
                    state.lobby_filter = filter;
                    state.lobby_selected = 0;
                }
            }
            let create_btn = ui.add(
                egui::Button::new(
                    RichText::new("+  Create Room")
                        .font(ui_semibold(12.5))
                        .color(CTA_FG),
                )
                .fill(CTA_BG)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(9))
                .min_size(Vec2::new(118.0, create_h)),
            );
            paint_focus_ring(ui, &create_btn);
            mp_zone.register(create_btn.id);
            if create_btn.clicked() {
                state.create_room_open = !state.create_room_open;
            }
        });
        ui.add_space(6.0);
        let field_w = (ui.available_width() - 80.0).max(160.0);
        draw_inline_join_bar(ui, field_w, &mut mp_zone);
    } else {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            for filter in OnlineLobbyFilter::ALL {
                let active = state.lobby_filter == filter;
                let pill = library_filter_pill(ui, filter.label(), active, compact);
                mp_zone.register(pill.id);
                if pill.clicked() {
                    state.lobby_filter = filter;
                    state.lobby_selected = 0;
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;

                let create_btn = ui.add(
                    egui::Button::new(
                        RichText::new("+  Create Room")
                            .font(ui_semibold(if compact { 12.5 } else { 13.0 }))
                            .color(CTA_FG),
                    )
                    .fill(CTA_BG)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(9))
                    .min_size(Vec2::new(if compact { 118.0 } else { 132.0 }, create_h)),
                );
                paint_focus_ring(ui, &create_btn);
                mp_zone.register(create_btn.id);
                if create_btn.clicked() {
                    state.create_room_open = !state.create_room_open;
                }

                let field_w = if compact { 160.0 } else { 244.0 };
                draw_inline_join_bar(ui, field_w, &mut mp_zone);
            });
        });
    }

    if let Some(err) = inline_error {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            status_dot(ui, ALERT);
            ui.label(RichText::new(err).font(ui_regular(11.5)).color(ALERT));
        });
    }

    // Optional inline Create Room panel (toggled by + Create Room or C hotkey).
    if state.create_room_open {
        ui.add_space(12.0);
        draw_create_room_panel(ui, snapshot, state, &mut mp_zone, commands);
    }

    ui.add_space(if compact { 8.0 } else { 12.0 });

    // 2. Quiet status strip: public room count + relay host left | Relay RTT + Refresh right.
    let filtered_rooms: Vec<&OpenRoomItem<'_>> = snapshot
        .open_rooms
        .iter()
        .filter(|room| matches_lobby_filter(room, state.lobby_filter))
        .collect();
    if !filtered_rooms.is_empty() {
        state.lobby_selected = state.lobby_selected.min(filtered_rooms.len() - 1);
    } else {
        state.lobby_selected = 0;
    }

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let count = snapshot.open_rooms.len();
        let noun = if count == 1 {
            "public room"
        } else {
            "public rooms"
        };
        let host = relay_display_host(snapshot.relay_url);
        let left_parts = [
            format!("{count} {noun} on {host}"),
            "Matched locally by ROM hash".to_owned(),
        ];
        let (lrect, _) = ui.allocate_exact_size(
            Vec2::new((ui.available_width() - 250.0).max(200.0), 22.0),
            Sense::hover(),
        );
        paint_dot_sep_lobby(
            ui.painter(),
            Pos2::new(lrect.left(), lrect.center().y),
            Align2::LEFT_CENTER,
            &left_parts,
            ui_regular(if compact { 11.5 } else { 12.0 }),
            TEXT_MUTED,
        );

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let refresh = ui.add(
                egui::Button::new(
                    RichText::new("Refresh")
                        .font(ui_medium(11.5))
                        .color(TEXT_SECONDARY),
                )
                .fill(RAIL_CARD_BG)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(7))
                .min_size(Vec2::new(66.0, 32.0)),
            );
            paint_focus_ring(ui, &refresh);
            mp_zone.register(refresh.id);
            if refresh.clicked() {
                commands.push(CouchCommand::RefreshOpenRooms);
            }

            if let Some(rtt) = snapshot.relay_rtt_ms {
                let mut relay_parts = vec![format!("Relay {rtt} ms")];
                if let Some(region) = snapshot.relay_region.filter(|s| !s.is_empty()) {
                    relay_parts.push(region.to_owned());
                }
                let font = mono_medium(11.5);
                let text_w: f32 = relay_parts
                    .iter()
                    .map(|p| {
                        ui.painter()
                            .layout_no_wrap(p.clone(), font.clone(), TEXT_MUTED)
                            .size()
                            .x
                    })
                    .sum::<f32>()
                    + 12.0 * (relay_parts.len().saturating_sub(1) as f32);
                let (rrect, _) =
                    ui.allocate_exact_size(Vec2::new(text_w.ceil() + 14.0, 22.0), Sense::hover());
                ui.painter()
                    .circle_filled(Pos2::new(rrect.left() + 4.0, rrect.center().y), 3.0, READY);
                paint_dot_sep_lobby(
                    ui.painter(),
                    Pos2::new(rrect.left() + 12.0, rrect.center().y),
                    Align2::LEFT_CENTER,
                    &relay_parts,
                    font,
                    TEXT_MUTED,
                );
            }
        });
    });

    ui.add_space(8.0);

    // 3. Public Room Cards (clean Obsidian Cinema rows, zero room-code / Watch / Ready-to-Join clutter).
    if filtered_rooms.is_empty() {
        egui::Frame::new()
            .fill(RAIL_CARD_BG)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::symmetric(24, 28))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let headline = snapshot
                    .open_rooms_status
                    .unwrap_or("No public rooms match this filter right now.");
                ui.label(
                    RichText::new(headline)
                        .font(ui_semibold(14.0))
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Create a room above, paste an invite link with Ctrl/Cmd+V, or refresh.",
                    )
                    .font(ui_regular(12.5))
                    .color(TEXT_MUTED),
                );
            });
    } else {
        let card_gap = if compact { 6.0 } else { 8.0 };
        for (idx, room) in filtered_rooms.iter().enumerate() {
            let selected = idx == state.lobby_selected;
            draw_lobby_room_card(
                ui,
                room,
                selected,
                compact,
                &mut state.cover_cache,
                &mut mp_zone,
                commands,
                &mut state.lobby_selected,
                idx,
            );
            if idx + 1 < filtered_rooms.len() {
                ui.add_space(card_gap);
            }
        }
    }

    ui.add_space(if compact { 8.0 } else { 14.0 });

    // 4. Bottom shortcut legend bar (`Enter Join Room | C Create Room | Ctrl/Cmd+V Paste Link | R Refresh`).
    draw_lobby_footer_legend(ui, snapshot.glyph_set);

    state.focus.register_zone(mp_zone);
    false
}

fn is_valid_relay_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("wss://")
        .or_else(|| trimmed.strip_prefix("ws://"));
    let Some(rest) = rest else {
        return false;
    };
    !rest.is_empty() && !rest.bytes().any(|b| b.is_ascii_whitespace())
}

fn draw_create_room_panel(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    mp_zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    elevated_card_frame().inner_margin(18).show(ui, |ui| {
        let avail_w = ui.available_width();
        ui.set_width(avail_w);
        ui.spacing_mut().item_spacing.y = 8.0;

        ui.horizontal(|ui| {
            ui.set_width(avail_w);
            ui.label(
                RichText::new("Create Online Room")
                    .font(display_font(17.5))
                    .color(TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let close = form_compact_button(ui, "Close", 32.0, false);
                mp_zone.register_with_rect(close.id, close.rect);
                if close.clicked() {
                    state.create_room_open = false;
                }
            });
        });

        let label_col_w = 110.0_f32.min(avail_w * 0.32);
        let control_w = (avail_w - label_col_w - 14.0).max(160.0);

        // Row 1: Your Name (2-column aligned form row).
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            ui.allocate_ui_with_layout(
                Vec2::new(label_col_w, FORM_INPUT_HEIGHT),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("Your Name")
                            .font(ui_medium(12.5))
                            .color(TEXT_SECONDARY),
                    );
                },
            );
            let name_id = form_text_input_id(ui, "create-room-name");
            let name_out = form_text_input(
                ui,
                "create-room-name",
                &mut state.player_name,
                FormTextInputOptions::default()
                    .with_placeholder("Player")
                    .with_width(control_w)
                    .with_char_limit(NAME_CHAR_LIMIT)
                    .with_dpad_focused(state.focus.is_focused_visible(name_id)),
                Some(mp_zone),
            );
            if name_out.changed {
                commands.push(CouchCommand::SetPlayerName(state.player_name.clone()));
            }
        });

        let selected_game = state
            .active_id
            .as_deref()
            .and_then(|id| snapshot.games.iter().find(|game| game.id == id))
            .filter(|game| game.available)
            .or_else(|| snapshot.games.iter().find(|game| game.available));

        if let Some(game) = selected_game {
            // Row 2: Selected Game.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                ui.allocate_ui_with_layout(
                    Vec2::new(label_col_w, 46.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new("Selected Game")
                                .font(ui_medium(12.5))
                                .color(TEXT_SECONDARY),
                        );
                    },
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let (art, _) = ui.allocate_exact_size(Vec2::new(64.0, 44.0), Sense::hover());
                    paint_game_cover_rounded(
                        ui.ctx(),
                        ui.painter(),
                        art,
                        &mut state.cover_cache,
                        game.id,
                        game.custom_cover,
                        game.content_hash,
                        "",
                        6,
                        Stroke::new(1.0, HAIRLINE_STRONG),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(game.title)
                                .font(display_font(16.0))
                                .color(TEXT),
                        )
                        .truncate(),
                    );
                });
            });

            // Row 3: Visibility (shared recessed form_segmented).
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                ui.allocate_ui_with_layout(
                    Vec2::new(label_col_w, 38.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new("Visibility")
                                .font(ui_medium(12.5))
                                .color(TEXT_SECONDARY),
                        );
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(control_w, 38.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        if let Some(picked) = form_segmented(
                            ui,
                            "create-room-privacy",
                            state.privacy,
                            &[
                                (RoomPrivacy::InviteOnly, "Invite Only"),
                                (RoomPrivacy::Unlisted, "Unlisted"),
                                (RoomPrivacy::Public, "Public"),
                            ],
                            FormSegmentedOptions::full_width().with_height(32.0),
                            Some(mp_zone),
                        ) {
                            state.privacy = picked;
                        }
                    },
                );
            });
        } else {
            ui.label(
                RichText::new("Add a game to your Library to host an online room.")
                    .font(ui_regular(12.5))
                    .color(TEXT_MUTED),
            );
        }

        // Row 4: Custom Relay (Advanced) using shared form_disclosure.
        // Relay URL commits ONLY on Enter/blur when valid (or preset click),
        // never on every keystroke, with inline error directly under the field.
        let relay_host = relay_display_host(&state.relay_url).to_owned();
        let _ = form_disclosure(
            ui,
            "create-room-custom-relay",
            "Custom Relay (Advanced)",
            Some(&relay_host),
            false,
            Some(mp_zone),
            |ui, inner_zone| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let mut zone_opt = inner_zone;
                let is_prod = state.relay_url.trim() == PRODUCTION_RELAY_URL;
                let is_local = state.relay_url.trim() == LOCAL_RELAY_URL;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Relay URL")
                            .font(ui_medium(12.0))
                            .color(TEXT_SECONDARY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let local_resp = library_filter_pill(ui, "Local", is_local, false);
                        if let Some(z) = zone_opt.as_deref_mut() {
                            z.register_with_rect(local_resp.id, local_resp.rect);
                        }
                        if local_resp.clicked() && !is_local {
                            state.relay_url = LOCAL_RELAY_URL.to_owned();
                            state.last_committed_relay_url = LOCAL_RELAY_URL.to_owned();
                            commands.push(CouchCommand::SetRelayUrl(LOCAL_RELAY_URL.to_owned()));
                        }
                        let prod_resp = library_filter_pill(ui, "Production", is_prod, false);
                        if let Some(z) = zone_opt.as_deref_mut() {
                            z.register_with_rect(prod_resp.id, prod_resp.rect);
                        }
                        if prod_resp.clicked() && !is_prod {
                            state.relay_url = PRODUCTION_RELAY_URL.to_owned();
                            state.last_committed_relay_url = PRODUCTION_RELAY_URL.to_owned();
                            commands.push(CouchCommand::SetRelayUrl(
                                PRODUCTION_RELAY_URL.to_owned(),
                            ));
                        }
                    });
                });

                let trimmed_before = state.relay_url.trim().to_owned();
                let relay_error = (!trimmed_before.is_empty()
                    && !is_valid_relay_url(&trimmed_before))
                .then_some("Must start with wss:// (or ws:// for localhost)");
                let relay_id = form_text_input_id(ui, "create-room-relay-url");
                let relay_out = form_text_input(
                    ui,
                    "create-room-relay-url",
                    &mut state.relay_url,
                    FormTextInputOptions::default()
                        .with_placeholder(PRODUCTION_RELAY_URL)
                        .with_mono(true)
                        .with_char_limit(256)
                        .with_error(relay_error)
                        .with_dpad_focused(state.focus.is_focused_visible(relay_id)),
                    zone_opt,
                );
                let commit_requested = relay_out.submitted || relay_out.response.lost_focus();
                if commit_requested {
                    let trimmed = state.relay_url.trim();
                    if is_valid_relay_url(trimmed) && state.last_committed_relay_url != trimmed {
                        state.last_committed_relay_url = trimmed.to_owned();
                        commands.push(CouchCommand::SetRelayUrl(trimmed.to_owned()));
                    }
                }
            },
        );

        if let Some(game) = selected_game {
            let r = ui.available_rect_before_wrap();
            hline(ui, r, ui.cursor().top());
            ui.add_space(4.0);
            let description = match state.privacy {
                RoomPrivacy::InviteOnly => "Only players with your private invite link can join.",
                RoomPrivacy::Unlisted => {
                    "6-char code - Hidden from public directory."
                }
                RoomPrivacy::Public => "Anyone with this game can join.",
            };
            ui.horizontal(|ui| {
                ui.set_width(avail_w);
                ui.allocate_ui_with_layout(
                    Vec2::new((avail_w - 140.0).max(120.0), 36.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(description)
                                    .font(ui_regular(12.0))
                                    .color(TEXT_MUTED),
                            )
                            .truncate(),
                        );
                    },
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let host = form_primary_button(ui, "Host Room");
                    mp_zone.register_with_rect(host.id, host.rect);
                    if host.clicked() {
                        let id = game.id.to_owned();
                        state.create_room_open = false;
                        commands.push(match state.privacy {
                            RoomPrivacy::Public => CouchCommand::HostPublicRoom { id },
                            privacy => CouchCommand::HostOnline {
                                id,
                                private: privacy == RoomPrivacy::InviteOnly,
                            },
                        });
                    }
                });
            });
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_lobby_room_card(
    ui: &mut Ui,
    room: &OpenRoomItem<'_>,
    selected: bool,
    compact: bool,
    cover_cache: &mut CoverTextureCache,
    mp_zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
    lobby_selected: &mut usize,
    idx: usize,
) {
    let effective_status = if room.in_match {
        OpenRoomStatus::InMatch
    } else {
        room.status
    };
    let dimmed_row = matches!(
        effective_status,
        OpenRoomStatus::InMatch | OpenRoomStatus::Full
    );
    let fill = if dimmed_row {
        Color32::from_rgb(0x10, 0x13, 0x1B)
    } else {
        RAIL_CARD_BG
    };
    let stroke = if selected {
        Stroke::new(1.5, HOME_FOCUS_RING)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };
    let pad_x = if compact { 12 } else { 14 };
    let pad_y = if compact { 7 } else { 9 };

    let resp = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(pad_x, pad_y))
        .show(ui, |ui| {
            ui.set_width((ui.available_width()).max(0.0));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = if compact { 10.0 } else { 14.0 };

                // 10:7 box art thumbnail.
                let art_size = if compact {
                    Vec2::new(62.0, 42.0)
                } else {
                    Vec2::new(76.0, 52.0)
                };
                let (art_rect, _) = ui.allocate_exact_size(art_size, Sense::hover());
                let seed = if room.rom_sha256.is_empty() {
                    room.game_title
                } else {
                    room.rom_sha256
                };
                paint_game_cover_rounded(
                    ui.ctx(),
                    ui.painter(),
                    art_rect,
                    cover_cache,
                    seed,
                    room.custom_cover,
                    seed,
                    "",
                    7,
                    Stroke::new(1.0, HAIRLINE_STRONG),
                );

                // Title + metadata subtitle (zero room code!).
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(room.game_title)
                            .font(ui_semibold(if compact { 14.0 } else { 15.0 }))
                            .color(if dimmed_row { TEXT_SECONDARY } else { TEXT }),
                    );
                    let mut meta_parts = vec![format!("Host: {}", room.host_name)];
                    if let Some(region) = room.region.filter(|s| !s.is_empty()) {
                        meta_parts.push(region.to_owned());
                    }
                    if room.voice_enabled {
                        meta_parts.push("Voice on".to_owned());
                    }
                    let (mrect, _) = ui.allocate_exact_size(Vec2::new(280.0, 16.0), Sense::hover());
                    paint_dot_sep_lobby(
                        ui.painter(),
                        Pos2::new(mrect.left(), mrect.center().y),
                        Align2::LEFT_CENTER,
                        &meta_parts,
                        ui_regular(if compact { 11.0 } else { 12.0 }),
                        TEXT_MUTED,
                    );
                });

                // Right cluster: Action CTA | Neutral gray RTT pill | Slot counter + bars | Exception-only pill.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = if compact { 10.0 } else { 14.0 };

                    // Action button (`Join`, `Locate ROM`, or disabled `In Match` / `Full` -- never `Watch`).
                    let btn_w = if compact { 88.0 } else { 104.0 };
                    let btn_h = if compact { 28.0 } else { 34.0 };
                    match effective_status {
                        OpenRoomStatus::Joinable => {
                            let fill = if selected {
                                CTA_BG
                            } else {
                                Color32::from_rgb(0x1B, 0x20, 0x2C)
                            };
                            let fg = if selected { CTA_FG } else { TEXT };
                            let join = ui.add(
                                egui::Button::new(
                                    RichText::new("Join")
                                        .font(ui_semibold(if compact { 12.0 } else { 13.0 }))
                                        .color(fg),
                                )
                                .fill(fill)
                                .stroke(if selected {
                                    Stroke::NONE
                                } else {
                                    Stroke::new(1.0, HAIRLINE_STRONG)
                                })
                                .corner_radius(CornerRadius::same(8))
                                .min_size(Vec2::new(btn_w, btn_h)),
                            );
                            paint_focus_ring(ui, &join);
                            mp_zone.register(join.id);
                            if join.clicked() {
                                *lobby_selected = idx;
                                commands.push(CouchCommand::JoinRoom {
                                    code: room.code.to_owned(),
                                });
                            }
                        }
                        OpenRoomStatus::RomRequired => {
                            let locate = ui.add(
                                egui::Button::new(
                                    RichText::new("Locate ROM")
                                        .font(ui_medium(if compact { 11.5 } else { 12.5 }))
                                        .color(TEXT_SECONDARY),
                                )
                                .fill(Color32::from_rgb(0x17, 0x1B, 0x25))
                                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                                .corner_radius(CornerRadius::same(8))
                                .min_size(Vec2::new(btn_w, btn_h)),
                            );
                            paint_focus_ring(ui, &locate);
                            mp_zone.register(locate.id);
                            if locate.clicked() {
                                *lobby_selected = idx;
                                commands.push(CouchCommand::LocateRomForRoom {
                                    code: room.code.to_owned(),
                                    rom_sha256: room.rom_sha256.to_owned(),
                                });
                            }
                        }
                        OpenRoomStatus::WrongVersion
                        | OpenRoomStatus::InMatch
                        | OpenRoomStatus::Full => {
                            let label = match effective_status {
                                OpenRoomStatus::WrongVersion => "Wrong Version",
                                OpenRoomStatus::InMatch => "In Match",
                                _ => "Full",
                            };
                            let disabled = ui.add_enabled(
                                false,
                                egui::Button::new(
                                    RichText::new(label)
                                        .font(ui_medium(if compact { 11.5 } else { 12.5 }))
                                        .color(TEXT_MUTED),
                                )
                                .fill(Color32::from_rgb(0x14, 0x18, 0x21))
                                .stroke(Stroke::new(1.0, HAIRLINE))
                                .corner_radius(CornerRadius::same(8))
                                .min_size(Vec2::new(btn_w, btn_h)),
                            );
                            mp_zone.register_enabled(disabled.id, false);
                        }
                    }

                    // Neutral gray RTT pill (strictly neutral gray so amber is reserved for warnings).
                    if let Some(ping) = room.ping_ms {
                        let (pill_rect, _) =
                            ui.allocate_exact_size(Vec2::new(56.0, 26.0), Sense::hover());
                        ui.painter().rect(
                            pill_rect,
                            CornerRadius::same(7),
                            Color32::from_rgb(0x19, 0x1E, 0x29),
                            Stroke::new(1.0, HAIRLINE),
                            StrokeKind::Inside,
                        );
                        ui.painter().text(
                            pill_rect.center(),
                            Align2::CENTER_CENTER,
                            format!("{ping} ms"),
                            mono_medium(11.5),
                            TEXT_SECONDARY,
                        );
                    }

                    // Slot count `2 / 4` + 4 mini horizontal slot bars (fixed-size widget so right_to_left stays compact).
                    let max_seats = room.max_seats.clamp(2, 4);
                    let filled = room.seated_count.min(max_seats);
                    let (slot_rect, _) =
                        ui.allocate_exact_size(Vec2::new(54.0, 28.0), Sense::hover());
                    ui.painter().text(
                        Pos2::new(slot_rect.center().x, slot_rect.top() + 8.0),
                        Align2::CENTER_CENTER,
                        format!("{filled} / {max_seats}"),
                        mono_semibold(12.0),
                        if dimmed_row { TEXT_SECONDARY } else { TEXT },
                    );
                    let seg_w = 9.0;
                    let seg_h = 3.0;
                    let seg_gap = 3.0;
                    let total_seg_w = f32::from(max_seats) * seg_w
                        + f32::from(max_seats.saturating_sub(1)) * seg_gap;
                    let sx = slot_rect.center().x - total_seg_w * 0.5;
                    let sy = slot_rect.bottom() - 5.0;
                    for s in 0..max_seats {
                        let bar = Rect::from_min_size(
                            Pos2::new(sx + f32::from(s) * (seg_w + seg_gap), sy),
                            Vec2::new(seg_w, seg_h),
                        );
                        let col = if s < filled {
                            TEXT_SECONDARY
                        } else {
                            Color32::from_rgb(0x28, 0x2F, 0x3F)
                        };
                        ui.painter().rect_filled(bar, CornerRadius::same(1), col);
                    }

                    // Exception-only pills (ZERO badge on normal joinable rows!).
                    enum ExceptionBadge {
                        Amber(&'static str),
                        InMatch,
                    }
                    let badge = match effective_status {
                        OpenRoomStatus::InMatch => Some(ExceptionBadge::InMatch),
                        OpenRoomStatus::WrongVersion => {
                            Some(ExceptionBadge::Amber("Wrong Version"))
                        }
                        OpenRoomStatus::RomRequired => {
                            Some(ExceptionBadge::Amber("ROM Required"))
                        }
                        OpenRoomStatus::Joinable if room.cheats_enabled => {
                            Some(ExceptionBadge::Amber("Host Cheats"))
                        }
                        _ => None,
                    };
                    if let Some(badge) = badge {
                        let font = ui_medium(11.5);
                        match badge {
                            ExceptionBadge::Amber(label) => {
                                let fg = Color32::from_rgb(0xF0, 0xBE, 0x62);
                                let text_w = ui
                                    .painter()
                                    .layout_no_wrap(label.to_owned(), font.clone(), fg)
                                    .size()
                                    .x;
                                let (brect, _) = ui.allocate_exact_size(
                                    Vec2::new((text_w + 22.0).ceil(), 24.0),
                                    Sense::hover(),
                                );
                                ui.painter().rect(
                                    brect,
                                    CornerRadius::same(12),
                                    Color32::from_rgba_unmultiplied(229, 169, 60, 22),
                                    Stroke::new(
                                        1.0,
                                        Color32::from_rgba_unmultiplied(229, 169, 60, 92),
                                    ),
                                    StrokeKind::Inside,
                                );
                                ui.painter().text(
                                    brect.center(),
                                    Align2::CENTER_CENTER,
                                    label,
                                    font,
                                    fg,
                                );
                            }
                            ExceptionBadge::InMatch => {
                                let label = "In Match";
                                let text_w = ui
                                    .painter()
                                    .layout_no_wrap(label.to_owned(), font.clone(), TEXT_MUTED)
                                    .size()
                                    .x;
                                let (brect, _) = ui.allocate_exact_size(
                                    Vec2::new((text_w + 30.0).ceil(), 24.0),
                                    Sense::hover(),
                                );
                                ui.painter().rect(
                                    brect,
                                    CornerRadius::same(12),
                                    Color32::from_rgb(0x16, 0x1B, 0x24),
                                    Stroke::new(1.0, HAIRLINE),
                                    StrokeKind::Inside,
                                );
                                ui.painter().circle_filled(
                                    Pos2::new(brect.left() + 12.0, brect.center().y),
                                    3.2,
                                    READY,
                                );
                                ui.painter().text(
                                    Pos2::new(brect.left() + 20.0, brect.center().y),
                                    Align2::LEFT_CENTER,
                                    label,
                                    font,
                                    TEXT_MUTED,
                                );
                            }
                        }
                    }
                });
            });
        })
        .response;
    if resp.clicked() {
        *lobby_selected = idx;
    }
}

#[derive(Clone, Copy)]
enum LobbyLegendCap {
    Select,
    SwitchTab,
    Back,
    Key(&'static str),
}

fn paint_lobby_legend_cap(ui: &mut Ui, glyph_set: InputGlyphSet, cap: LobbyLegendCap) {
    let badge_h = 25.0;
    match (glyph_set, cap) {
        (_, LobbyLegendCap::Key(label)) => {
            let font = mono_medium(14.0);
            let w = (ui
                .painter()
                .layout_no_wrap(label.to_owned(), font.clone(), TEXT_SECONDARY)
                .size()
                .x
                + 14.0)
                .max(28.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(w, badge_h), Sense::hover());
            ui.painter().rect(
                rect,
                CornerRadius::same(5),
                SURFACE_ELEVATED,
                Stroke::new(1.0, HAIRLINE_STRONG),
                StrokeKind::Inside,
            );
            ui.painter()
                .text(rect.center(), Align2::CENTER_CENTER, label, font, TEXT_SECONDARY);
        }
        (InputGlyphSet::ShapeButtons, LobbyLegendCap::Select) => {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(badge_h), Sense::hover());
            ui.painter().circle(
                rect.center(),
                badge_h * 0.5 - 0.5,
                SURFACE_ELEVATED,
                Stroke::new(1.2, PS_CROSS_BLUE.gamma_multiply(0.8)),
            );
            paint_ps_shape(ui.painter(), rect.center(), 5.5, PsShape::Cross, PS_CROSS_BLUE);
        }
        (InputGlyphSet::ShapeButtons, LobbyLegendCap::Back) => {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(badge_h), Sense::hover());
            ui.painter().circle(
                rect.center(),
                badge_h * 0.5 - 0.5,
                SURFACE_ELEVATED,
                Stroke::new(1.2, PS_CIRCLE_RED.gamma_multiply(0.8)),
            );
            paint_ps_shape(ui.painter(), rect.center(), 5.5, PsShape::Circle, PS_CIRCLE_RED);
        }
        (InputGlyphSet::ClassicSixButton, LobbyLegendCap::Select) => {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(badge_h), Sense::hover());
            paint_n64_button_badge(ui.painter(), rect.center(), badge_h, N64Button::A);
        }
        (InputGlyphSet::ClassicSixButton, LobbyLegendCap::Back) => {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(badge_h), Sense::hover());
            paint_n64_button_badge(ui.painter(), rect.center(), badge_h, N64Button::B);
        }
        (set, LobbyLegendCap::SwitchTab) => {
            let label = format!(
                "{}/{}",
                set.cap_label(UiAction::PrevTab),
                set.cap_label(UiAction::NextTab)
            );
            let font = mono_semibold(14.0);
            let w = (ui
                .painter()
                .layout_no_wrap(label.clone(), font.clone(), TEXT_SECONDARY)
                .size()
                .x
                + 14.0)
                .max(40.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(w, badge_h), Sense::hover());
            ui.painter().rect(
                rect,
                CornerRadius::same(6),
                SURFACE_ELEVATED,
                Stroke::new(1.0, HAIRLINE_STRONG),
                StrokeKind::Inside,
            );
            ui.painter()
                .text(rect.center(), Align2::CENTER_CENTER, label, font, TEXT_SECONDARY);
        }
        (_, LobbyLegendCap::Select) => {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(badge_h), Sense::hover());
            ui.painter().circle(
                rect.center(),
                badge_h * 0.5 - 0.5,
                RAISED,
                Stroke::new(1.2, READY.gamma_multiply(0.8)),
            );
            ui.painter()
                .text(rect.center(), Align2::CENTER_CENTER, "A", mono_semibold(14.0), TEXT);
        }
        (_, LobbyLegendCap::Back) => {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(badge_h), Sense::hover());
            ui.painter().circle(
                rect.center(),
                badge_h * 0.5 - 0.5,
                RAISED,
                Stroke::new(1.2, ALERT.gamma_multiply(0.8)),
            );
            ui.painter()
                .text(rect.center(), Align2::CENTER_CENTER, "B", mono_semibold(14.0), TEXT);
        }
    }
}

fn draw_lobby_footer_legend(ui: &mut Ui, glyph_set: InputGlyphSet) {
    let hints: Vec<(LobbyLegendCap, &str)> = if glyph_set.is_gamepad() {
        vec![
            (LobbyLegendCap::Select, "Select"),
            (LobbyLegendCap::SwitchTab, "Switch Tab"),
            (LobbyLegendCap::Back, "Back"),
        ]
    } else {
        vec![
            (LobbyLegendCap::Key("Enter"), "Select"),
            (LobbyLegendCap::Key("C"), "Create Room"),
            (LobbyLegendCap::Key("Ctrl/Cmd+V"), "Paste Link"),
            (LobbyLegendCap::Key("R"), "Refresh"),
        ]
    };

    let draw_hints = |ui: &mut Ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        for (idx, (cap, lbl)) in hints.iter().copied().enumerate() {
            if idx > 0 {
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::new(10.0, 25.0), Sense::hover());
                ui.painter()
                    .circle_filled(dot_rect.center(), 1.5, TEXT_MUTED);
            }
            paint_lobby_legend_cap(ui, glyph_set, cap);
            ui.label(
                RichText::new(lbl)
                    .font(ui_regular(14.0))
                    .color(TEXT_MUTED),
            );
        }
    };
    if ui.available_width() >= 480.0 {
        ui.horizontal(draw_hints);
    } else {
        ui.horizontal_wrapped(draw_hints);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::couch::model::{InputGlyphSet, LaunchRoute};
    use crate::couch::theme::apply_couch_theme;

    fn run_home_ui(
        ctx: &egui::Context,
        snap: &CouchHomeSnapshot<'_>,
        state: &mut HomeState,
        size: Vec2,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Vec<CouchCommand>) {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            events,
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(1.0);
        let mut scale_mode = UiScaleMode::Compact;
        let mut commands = Vec::new();
        let mut out = ctx.run_ui(raw, |ui| {
            let _ = draw_home(
                ui,
                snap,
                state,
                &mut scale_mode,
                false,
                None,
                None,
                None,
                &mut commands,
            );
        });
        out.textures_delta.clear();
        (out, commands)
    }

    fn text_occurrences(out: &egui::FullOutput, text: &str) -> usize {
        out.shapes
            .iter()
            .filter(|clipped| match &clipped.shape {
                egui::Shape::Text(shape) => shape.galley.text() == text,
                _ => false,
            })
            .count()
    }

    fn find_label(out: &egui::FullOutput, text: &str) -> Option<Pos2> {
        out.shapes.iter().find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(shape) if shape.galley.text() == text => {
                Some(shape.visual_bounding_rect().center())
            }
            _ => None,
        })
    }

    fn click_events(pos: Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn cinema_gallery_shows_dynamic_genres_spotless_cards_and_adaptive_dock_hints() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let games = [
            CouchGame {
                id: "starlight",
                title: "Starlight Harbor",
                raw_title: Some("STARLIGHT_HARBOR_U"),
                genre: Some("Puzzle"),
                year: Some(1998),
                developer: Some("Harbor Works"),
                players: Some("1-2P"),
                summary: Some("Cozy lighthouse block-stacking puzzle across coastal stages."),
                detail: Some("USA / Native AOT"),
                disambiguator: Some("usa.z64"),
                content_hash: "11",
                native: NativeStatus::Ready,
                native_elapsed: None,
                recent: false,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: false,
                duplicate_count: 2,
                custom_cover: None,
                has_custom_cover: false,
            },
            CouchGame {
                id: "alpenglow",
                title: "Alpenglow GP",
                raw_title: None,
                genre: Some("Racing"),
                year: Some(1999),
                developer: Some("Alpine Soft"),
                players: Some("1-4P"),
                summary: Some("Fast mountain circuit racing for up to four players."),
                detail: Some("JPN / Cached Native"),
                disambiguator: None,
                content_hash: "22",
                native: NativeStatus::Compiling,
                native_elapsed: Some(std::time::Duration::from_secs(7)),
                recent: true,
                available: true,
                launch_route: LaunchRoute::BuildingAndWait,
                favorite: true,
                duplicate_count: 0,
                custom_cover: None,
                has_custom_cover: false,
            },
        ];

        // Desktop 1280x760 with KeyboardMouse input
        let snap = CouchHomeSnapshot {
            games: &games,
            continue_game_id: Some("alpenglow"),
            glyph_set: InputGlyphSet::KeyboardMouse,
            ..CouchHomeSnapshot::default()
        };
        let mut state = HomeState::default();
        let _ = run_home_ui(&ctx, &snap, &mut state, Vec2::new(1280.0, 760.0), Vec::new());
        let (out, _) = run_home_ui(&ctx, &snap, &mut state, Vec2::new(1280.0, 760.0), Vec::new());

        assert_eq!(state.active_id.as_deref(), Some("alpenglow"));
        assert_eq!(state.grid_columns(), 4);
        // Clean 4-tab top bar
        for tab_name in ["Library", "Free Games", "Online", "Settings"] {
            assert!(find_label(&out, tab_name).is_some(), "missing tab {tab_name}");
        }
        // Dynamic genre pills contain ONLY genres present in the library
        assert!(find_label(&out, "All").is_some());
        assert!(find_label(&out, "Favorites").is_some());
        assert!(find_label(&out, "Puzzle").is_some());
        assert!(find_label(&out, "Racing").is_some());
        assert!(find_label(&out, "Sports").is_none());
        // Keyboard mode hides LB/RB bumper hints and shows keyboard dock legend
        assert!(find_label(&out, "LB").is_none());
        assert!(find_label(&out, "Enter").is_some());
        assert!(find_label(&out, "Saves").is_some());
        assert!(find_label(&out, "Options").is_some());
        // Spotless cards: zero region pills, zero per-card duplicate/disambiguator spam
        assert!(find_label(&out, "USA").is_none());
        assert!(find_label(&out, "JPN").is_none());
        assert!(find_label(&out, "3 copies").is_none());
        assert!(find_label(&out, "usa.z64").is_none());
        assert!(find_label(&out, "Build Native").is_none());
        // Focused game's live engine status appears in the bottom launch dock
        assert!(find_label(&out, "Compiling...").is_some());
        assert!(find_label(&out, "Instant Play").is_none());

        // Clicking a genre pill filters the grid
        let puzzle_pos = find_label(&out, "Puzzle").unwrap();
        let _ = run_home_ui(
            &ctx,
            &snap,
            &mut state,
            Vec2::new(1280.0, 760.0),
            click_events(puzzle_pos),
        );
        let (filtered_out, _) =
            run_home_ui(&ctx, &snap, &mut state, Vec2::new(1280.0, 760.0), Vec::new());
        assert_eq!(state.active_id.as_deref(), Some("starlight"));
        assert!(find_label(&filtered_out, "Ready").is_some());
        assert!(find_label(&filtered_out, "3 copies").is_some());

        // Couch TV 853x480 logical with Gamepad input switches to 3 columns and gamepad hints
        let gp_snap = CouchHomeSnapshot {
            glyph_set: InputGlyphSet::StandardAbxy,
            ..snap
        };
        let _ = run_home_ui(&ctx, &gp_snap, &mut state, Vec2::new(853.0, 480.0), Vec::new());
        let (gp_out, _) =
            run_home_ui(&ctx, &gp_snap, &mut state, Vec2::new(853.0, 480.0), Vec::new());
        assert_eq!(state.grid_columns(), 3);
        assert!(find_label(&gp_out, "LB").is_some());
        assert!(find_label(&gp_out, "RB").is_some());
        assert!(find_label(&gp_out, "Switch Tab").is_some());
        assert!(find_label(&gp_out, "Genre").is_none());
        assert!(find_label(&gp_out, "Enter").is_none());
        // Saves stays visible and focusable on the Launch Dock for gamepad users too.
        assert_eq!(text_occurrences(&gp_out, "Saves"), 1);
        let saves_pos = find_label(&gp_out, "Saves").expect("gamepad dock must show Saves");
        assert!(
            state.focus.zones().iter().any(|z| {
                z.enabled_controls().any(|c| {
                    z.control_rect(c.id)
                        .is_some_and(|rect| rect.contains(saves_pos))
                })
            }),
            "gamepad Launch Dock Saves button must be registered in FocusZone"
        );
    }
}

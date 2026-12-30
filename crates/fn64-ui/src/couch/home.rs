//! The Home view (Library Hero & Shelf, Multiplayer, Add ROM).

use std::time::Instant;

use egui::{Color32, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::cover::{
    cover_art, paint_cover, paint_game_cover, AmbientBackdropCache, CoverTextureCache,
};
use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::free_games_modal::FreeGamesModalState;
use super::ftue::{self, FtueViewState};
use super::glyphs::{draw_footer_hint_bar, UiAction, UiActionHint};
use super::icons::{paint_icon, Icon};
use super::join_modal::{invite_layout, JoinModalState};
use super::logo::paint_app_mark;
use super::model::{
    save_label, BuildCenterUi, BuildTrialUi, CouchCommand, CouchGame, CouchHomeSnapshot,
    EngineMode, EnginePillTone, EngineStatusPill, GameSettingsModalState, HomeTab, LaunchCard,
    LaunchStage, ModProfilePreviewUi, NativeStatus, PortOccupant, SaveChipChoice, LOCAL_RELAY_URL,
    PRODUCTION_RELAY_URL,
};
use super::room::draw_lobby;
use super::theme::{
    display_font, mono_medium, ui_medium, ui_regular, ui_semibold, UiScaleMode, ALERT, BUILDING,
    CANVAS, FOCUS_RING, HAIRLINE, HAIRLINE_STRONG, RAISED, READY, SURFACE_ELEVATED, TEXT,
    TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{
    automatic_native_switch, card_frame, child_at, compact_action_button, drop_zone,
    elevated_card_frame, engine_status_pill, hline, native_status, paint_focus_ring, port_badge,
    port_status, primary_button, secondary_button, status_dot, tab, BUILD_NATIVE, COMPILE_NATIVE,
    STOP_NATIVE,
};

const TOP_BAR: f32 = 56.0;
const COUCH_BAR: f32 = 58.0;
const MARGIN: f32 = 76.0;
/// Room around the shelf for the selection ring.
const RING: f32 = 6.0;
const FOCUS_GLIDE_SECS: f32 = 0.14;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum RoomPrivacy {
    InviteOnly,
    #[default]
    Unlisted,
    Public,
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
    /// used by Multiplayer Host and preserved across reorders while filtered.
    pub active_id: Option<String>,
    /// Case-insensitive multi-term filter applied to the current shelf.
    pub search_query: String,
    /// Shortcut filter showing only recently played games.
    pub recent_only: bool,
    /// Shortcut filter showing only starred favorite games.
    pub favorites_only: bool,
    /// Whether the inline Native Build Center detail panel is expanded.
    pub build_center_open: bool,
    /// GPU texture cache for opt-in local custom cover images.
    pub cover_cache: CoverTextureCache,
    /// Pre-blurred `64×36` Bayer-dithered ambient backdrop reacting to focused game.
    pub ambient: AmbientBackdropCache,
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
    pub chat_input: String,
    /// Multiline `.gs` cheat paste buffer for the Home per-game settings panel.
    pub cheat_input: String,
    /// Inline smart join bar input in the Library hero (`#1272`).
    pub inline_join_input: String,
    /// Last `continue_game_id` automatically applied on initial launch (`#1257`).
    applied_continue_id: Option<String>,
    /// Persistent state for the welcome view (`#1272`).
    pub ftue: FtueViewState,
    /// Persistent state for the Frictionless Join Room modal.
    pub join_modal: JoinModalState,
    /// Persistent state for the Free Open-Source Games modal.
    pub free_games_modal: FreeGamesModalState,
    /// Per-frame dual-input focus graph across hero, library, and lobby zones.
    pub focus: FocusGraph,
}

impl HomeState {
    pub(super) fn has_active_filter(&self) -> bool {
        self.recent_only || self.favorites_only || !self.search_query.trim().is_empty()
    }

    pub(super) fn clear_filter(&mut self) {
        self.search_query.clear();
        self.recent_only = false;
        self.favorites_only = false;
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
        // ease_out_cubic
        let t = 1.0 - (1.0 - raw).powi(3);
        let lerp_pos =
            |a: egui::Pos2, b: egui::Pos2| egui::pos2(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
        Rect::from_min_max(
            lerp_pos(from.min, fallback.min),
            lerp_pos(from.max, fallback.max),
        )
    }
}

/// Whether `game` matches the shelf's text query and Recent/Favorites filters.
fn matches_shelf_filter_all(
    game: &CouchGame<'_>,
    query: &str,
    recent_only: bool,
    favorites_only: bool,
) -> bool {
    if recent_only && !game.recent {
        return false;
    }
    if favorites_only && !game.favorite {
        return false;
    }
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    let title = game.title.to_ascii_lowercase();
    let disambiguator = game.disambiguator.map(str::to_ascii_lowercase);
    let detail = game.detail.map(str::to_ascii_lowercase);
    query.split_whitespace().all(|term| {
        let term = term.to_ascii_lowercase();
        title.contains(&term)
            || disambiguator
                .as_ref()
                .is_some_and(|text| text.contains(&term))
            || detail.as_ref().is_some_and(|text| text.contains(&term))
    })
}

/// Indices into `games` that match the current shelf filter, preserving order.
pub(super) fn filtered_indices(
    games: &[CouchGame<'_>],
    query: &str,
    recent_only: bool,
    favorites_only: bool,
) -> Vec<usize> {
    games
        .iter()
        .enumerate()
        .filter_map(|(index, game)| {
            matches_shelf_filter_all(game, query, recent_only, favorites_only).then_some(index)
        })
        .collect()
}

/// Keep selection pinned to `state.preferred_id` when that game is visible;
/// while a filter temporarily hides `preferred_id`, pin the visible fallback
/// by `state.active_id` so host reorders never drift and Multiplayer Host
/// always targets the displayed game.
pub(super) fn resolve_selection(games: &[CouchGame<'_>], visible: &[usize], state: &mut HomeState) {
    if let Some(id) = state.preferred_id.as_deref() {
        if let Some(pos) = visible.iter().position(|&idx| games[idx].id == id) {
            state.selected = pos;
            state.active_id = Some(id.to_owned());
            return;
        }
        // Only forget the remembered id if the host removed it from the shelf.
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

const SEARCH_CHAR_LIMIT: usize = 80;
/// A room link holds the relay URL and a join key besides the code.
const JOIN_CHAR_LIMIT: usize = 512;
const NAME_CHAR_LIMIT: usize = 24;

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_home(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    scale_mode: &mut UiScaleMode,
    hovering_file: bool,
    notice: Option<&str>,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut ptt_held = false;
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
            return false;
        }
    }

    state.focus.begin_frame();
    let screen = ui.ctx().content_rect();
    ui.painter().rect_filled(screen, CornerRadius::ZERO, CANVAS);

    // Pre-blurred 64×36 Bayer-dithered ambient cinema wash reacting to focused cover.
    let visible = filtered_indices(
        snapshot.games,
        &state.search_query,
        state.recent_only,
        state.favorites_only,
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
    let online_setup = state.tab == HomeTab::Multiplayer && snapshot.room.is_none();
    if state.tab == HomeTab::Library || online_setup {
        if let Some(&idx) = visible.get(state.selected) {
            let game = &snapshot.games[idx];
            state.ambient.paint(
                ui.ctx(),
                ui.painter(),
                screen,
                game.id,
                game.content_hash,
                game.title,
                game.custom_cover,
            );
            if !online_setup
                && snapshot.launch.is_none()
                && snapshot.mod_profile_preview.is_none()
                && snapshot.game_settings.is_none()
            {
                let art = Rect::from_min_max(
                    egui::pos2(screen.left() + screen.width() * 0.27, screen.top()),
                    egui::pos2(screen.right(), screen.top() + screen.height() * 0.75),
                );
                paint_game_cover(
                    ui.ctx(),
                    ui.painter(),
                    art,
                    &mut state.cover_cache,
                    game.id,
                    game.custom_cover,
                    game.content_hash,
                    "",
                );
                let clear = Color32::TRANSPARENT;
                let dark = CANVAS.linear_multiply(0.52);
                let shade = super::cover::paint_gradient_quad;
                let lead = Rect::from_min_max(screen.min, art.left_bottom());
                shade(ui.painter(), lead, 0., clear, CANVAS, clear, CANVAS);
                shade(ui.painter(), art, 0., CANVAS, clear, CANVAS, clear);
                shade(ui.painter(), art, 0., dark, clear, dark, clear);
                shade(ui.painter(), art, 0., dark, dark, clear, clear);
                let mut fade = art;
                fade.set_top(art.center().y);
                shade(ui.painter(), fade, 0., clear, clear, CANVAS, CANVAS);
            }
        }
    }

    let top = Rect::from_min_size(screen.min, Vec2::new(screen.width(), TOP_BAR));
    let footer = state.tab == HomeTab::Multiplayer && snapshot.room.is_some();
    let bottom = Rect::from_min_max(
        egui::pos2(
            screen.left(),
            (screen.bottom() - if footer { COUCH_BAR } else { 0. }).max(top.bottom()),
        ),
        screen.max,
    );
    let pad_x = MARGIN.min(screen.width() * 0.045);
    let mut body = Rect::from_min_max(
        egui::pos2(screen.left(), top.bottom()),
        egui::pos2(screen.right(), bottom.top()),
    )
    .shrink2(Vec2::new(pad_x, 12.0));
    if online_setup && snapshot.launch.is_none() && snapshot.mod_profile_preview.is_none() {
        let inset = ((body.width() - 760.0) * 0.5).max(0.0);
        body = body.shrink2(Vec2::new(inset, 0.0));
        body.min.y += ((body.height() - 560.0) * 0.35).max(0.0);
    }

    draw_top_bar(
        &mut child_at(ui, top),
        top,
        snapshot,
        state,
        scale_mode,
        commands,
    );

    let mut body_ui = child_at(ui, body);
    egui::ScrollArea::vertical()
        .id_salt("fn64-couch-home")
        .auto_shrink([false, false])
        .show(&mut body_ui, |ui| {
            if let Some(error) = snapshot.error.or(notice) {
                ui.label(RichText::new(error).font(ui_medium(13.0)).color(ALERT));
            }
            if let Some(status) = snapshot.status {
                ui.label(
                    RichText::new(status)
                        .font(ui_regular(13.0))
                        .color(TEXT_MUTED),
                );
            }
            if let Some(launch) = &snapshot.launch {
                draw_launch(ui, launch, commands);
                return;
            }
            if let Some(preview) = &snapshot.mod_profile_preview {
                draw_mod_profile_preview(ui, preview, commands);
                return;
            }
            if let Some(settings) = &snapshot.game_settings {
                draw_game_settings_panel(ui, settings, &mut state.cheat_input, commands);
                return;
            }
            match state.tab {
                HomeTab::Library => {
                    draw_library(ui, snapshot, state, hovering_file, commands);
                }
                HomeTab::Multiplayer => {
                    ptt_held = draw_multiplayer(ui, snapshot, state, commands);
                }
                HomeTab::AddRom => {
                    let height = (ui.available_height() - 4.0).max(180.0);
                    draw_drop_prompt(
                        ui,
                        Vec2::new(ui.available_width(), height),
                        hovering_file,
                        commands,
                    );
                }
            }
        });

    if footer {
        ui.painter().rect_filled(
            bottom,
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(6, 7, 10, 235),
        );
        hline(ui, screen, bottom.top());
        draw_couch_bar(
            ui,
            bottom.shrink2(Vec2::new(pad_x, 8.0)),
            snapshot,
            commands,
        );
    }
    state.focus.ensure_valid_focus();
    ptt_held
}

fn draw_top_bar(
    ui: &mut Ui,
    rect: Rect,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    scale_mode: &mut UiScaleMode,
    commands: &mut Vec<CouchCommand>,
) {
    ui.set_min_size(rect.size());
    ui.horizontal_centered(|ui| {
        ui.add_space(MARGIN.min(rect.width() * 0.045));
        let (mark, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
        paint_app_mark(ui.painter(), mark);
        ui.add_space(2.0);
        ui.label(RichText::new("fn64").font(display_font(24.0)).color(TEXT));
        ui.add_space(if rect.width() > 900. { 32. } else { 4. });
        // Behind a waiting game there is no tab to see.
        ui.add_enabled_ui(snapshot.launch.is_none(), |ui| {
            for (value, label) in [
                (HomeTab::Library, "Library"),
                (HomeTab::Multiplayer, "Multiplayer"),
            ] {
                if tab(ui, label, state.tab == value) {
                    state.tab = value;
                }
                ui.add_space(4.0);
            }
        });
        if rect.width() > 860. && state.tab == HomeTab::Library && snapshot.launch.is_none() {
            let rooms = match snapshot.open_rooms.len() {
                0 => "Join by Code".to_owned(),
                1 => "1 Open Room Live".to_owned(),
                n => format!("{n} Open Rooms Live"),
            };
            if snapshot.open_rooms.is_empty() {
                let join = secondary_button(ui, &rooms);
                egui::Popup::from_toggle_button_response(&join)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.set_min_width(250.);
                        let join_field = ui.add(
                            egui::TextEdit::singleline(&mut state.inline_join_input)
                                .layouter(&mut invite_layout)
                                .hint_text("Room code or invite link")
                                .margin(egui::Margin::symmetric(10, 6))
                                .desired_width(220.0)
                                .char_limit(JOIN_CHAR_LIMIT),
                        );

                        let trimmed = state.inline_join_input.trim().to_owned();
                        let submitted = join_field.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            && !trimmed.is_empty();
                        let join_btn = ui
                            .add_enabled_ui(!trimmed.is_empty(), |ui| secondary_button(ui, "Join"))
                            .inner;

                        if submitted || (join_btn.clicked() && !trimmed.is_empty()) {
                            state.join_modal.input = trimmed.clone();
                            state.join_modal.last_preflight_input = trimmed.clone();
                            commands.push(CouchCommand::OpenJoinModal);
                            commands.push(CouchCommand::RunInvitePreflight { code: trimmed });
                        }

                        if ui.button("Open Rooms").clicked() {
                            commands.push(CouchCommand::OpenJoinModal);
                        }
                    });
            } else if secondary_button(ui, &rooms).clicked() {
                commands.push(CouchCommand::OpenJoinModal);
            }
        }
        if snapshot.launch.is_some()
            || snapshot.mod_profile_preview.is_some()
            || snapshot.game_settings.is_some()
        {
            return;
        }
        let settings = secondary_button(ui, "Settings");
        egui::Popup::from_toggle_button_response(&settings)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_min_width(226.);
                ui.spacing_mut().item_spacing.y = 7.;
                let mut auto = snapshot.auto_fetch_art;
                if ui
                    .checkbox(&mut auto, "Fetch Box Art Automatically")
                    .changed()
                {
                    commands.push(CouchCommand::SetAutoFetchArt(auto));
                }
                if let Some(mut save) = snapshot.ftue.as_ref().map(|f| f.auto_save_on_exit) {
                    if ui.checkbox(&mut save, "Auto-save on exit").changed() {
                        commands.push(CouchCommand::SetAutoSaveEnabled(save));
                    }
                }
                if ui.button(scale_mode.label()).clicked() {
                    *scale_mode = scale_mode.toggled();
                    ui.ctx().request_repaint();
                }
                ui.separator();
                if ui.button("Open ROM...").clicked() {
                    commands.push(CouchCommand::OpenRomDialog);
                    ui.close();
                }
                ui.collapsing("Advanced", |ui| {
                    automatic_native_switch(ui, snapshot.automatic_native, commands);
                    if let Some(mut play_now) = snapshot.play_while_building {
                        if ui.checkbox(&mut play_now, "Play while building").changed() {
                            commands.push(CouchCommand::SetPlayWhileBuilding(play_now));
                            ui.close();
                        }
                    }
                    if snapshot
                        .games
                        .iter()
                        .any(|game| game.available && game.native.can_compile())
                        && ui.button("Compile All Native").clicked()
                    {
                        commands.push(CouchCommand::CompileAllNative);
                        ui.close();
                    }
                    if let Some(center) = &snapshot.build_center {
                        let label = if center.active_count > 0 {
                            format!("Build Center ({})", center.active_count)
                        } else {
                            "Build Center".to_owned()
                        };
                        if ui.button(label).clicked() {
                            state.build_center_open = !state.build_center_open;
                            state.tab = HomeTab::Library;
                            ui.close();
                        }
                    }
                });
            });
    });
}

fn draw_mod_profile_preview(
    ui: &mut Ui,
    preview: &ModProfilePreviewUi<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new(format!("Mod Profile Preview — {}", preview.profile_id))
                .font(display_font(22.0))
                .color(TEXT),
        );
        ui.label(
            RichText::new(format!(
                "Receipt {} / Sim policy {} / Isolated offline dynamic runtime",
                preview.receipt_prefix, preview.sim_policy_prefix
            ))
            .font(mono_medium(11.5))
            .color(TEXT_MUTED),
        );
        ui.add_space(6.0);
        ui.label(format!("Source ROM: {}", preview.source_summary));
        ui.label(format!("Derived ROM: {}", preview.derived_summary));
        ui.label(format!("Effects: {}", preview.effects_summary));
        ui.label(format!("Permissions: {}", preview.permissions_summary));
        if let Some(conflicts) = preview.conflicts_summary {
            ui.label(RichText::new(format!("Conflicts: {conflicts}")).color(ALERT));
        }
        ui.label(
            RichText::new(format!("Isolated save: {}", preview.save_location))
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
        );
        if !preview.packages.is_empty() {
            ui.add_space(6.0);
            ui.label(
                RichText::new("Ordered Packages")
                    .font(ui_semibold(12.5))
                    .color(TEXT_SECONDARY),
            );
            for (idx, pkg) in preview.packages.iter().enumerate() {
                ui.label(
                    RichText::new(format!(
                        "{}. {}@{} — {} [{}]",
                        idx + 1,
                        pkg.id,
                        pkg.version,
                        pkg.summary,
                        pkg.permissions
                    ))
                    .font(ui_regular(12.0))
                    .color(TEXT_MUTED),
                );
            }
        }
        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            let approve_label = if preview.already_approved {
                "Launch Approved Mod Profile"
            } else {
                "Approve & Launch Mod Profile"
            };
            if primary_button(ui, approve_label).clicked() {
                commands.push(CouchCommand::ApproveAndLaunchModProfile);
            }
            if secondary_button(ui, "Launch Unmodified").clicked() {
                commands.push(CouchCommand::LaunchUnmodifiedFromModPreview);
            }
            if secondary_button(ui, "Cancel").clicked() {
                commands.push(CouchCommand::DismissModProfilePreview);
            }
        });
    });
}

fn draw_game_settings_panel(
    ui: &mut Ui,
    settings: &GameSettingsModalState<'_>,
    cheat_input: &mut String,
    commands: &mut Vec<CouchCommand>,
) {
    let game_id = settings.game_id.to_owned();
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Saves & Game Settings - {}", settings.title))
                    .font(display_font(22.0))
                    .color(TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if secondary_button(ui, "Back to Library").clicked() {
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
            RichText::new("SAVE FILES")
                .font(ui_semibold(11.5))
                .color(TEXT_MUTED),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(settings.save_file_summary)
                .font(ui_regular(12.5))
                .color(TEXT_SECONDARY),
        );
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if primary_button(ui, "Show Save Files").clicked() {
                commands.push(CouchCommand::ShowSaveFiles {
                    id: Some(game_id.clone()),
                });
            }
            if ui
                .add_enabled_ui(!settings.in_room, |ui| {
                    secondary_button(ui, "Open In-Game Save States")
                })
                .inner
                .clicked()
            {
                commands.push(CouchCommand::BootToSaveManager {
                    id: game_id.clone(),
                });
            }
        });

        ui.add_space(12.0);
        ui.label(
            RichText::new("SAVE CHIP")
                .font(ui_semibold(11.5))
                .color(TEXT_MUTED),
        );
        ui.add_space(4.0);
        if let Some(detected) = settings.detected_save_chip.filter(|s| !s.is_empty()) {
            ui.label(
                RichText::new(format!("Detected: {detected}"))
                    .font(ui_regular(12.0))
                    .color(TEXT_MUTED),
            );
        }
        let has_sha = settings.rom_sha256.is_some();
        ui.add_enabled_ui(has_sha && !settings.in_room, |ui| {
            ui.horizontal_wrapped(|ui| {
                for chip in SaveChipChoice::ALL {
                    let active = settings.save_chip == chip;
                    if ui.selectable_label(active, chip.label()).clicked() && !active {
                        commands.push(CouchCommand::SetGameSaveChip {
                            id: Some(game_id.clone()),
                            chip,
                        });
                    }
                }
            });
        });
        if !has_sha {
            ui.label(
                RichText::new("Launch this game once or let library indexing finish to save a per-game chip override.")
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
                ui.add_space(12.0);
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
    });
}

fn format_build_elapsed(elapsed: std::time::Duration) -> String {
    let total_secs = elapsed.as_secs();
    format!("{}:{:02}", total_secs / 60, total_secs % 60)
}

fn draw_launch(ui: &mut Ui, launch: &LaunchCard<'_>, commands: &mut Vec<CouchCommand>) {
    let size = (ui.available_width() * 0.058).clamp(28.0, 68.0);
    ui.add_space((ui.available_height() * 0.32).clamp(12.0, 290.0));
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
                    NativeStatus::Queued => "Waiting to start...",
                    NativeStatus::Discovering => "Reading the game...",
                    NativeStatus::Compiling => "Building native version...",
                    NativeStatus::TrialQueued => "Waiting to check...",
                    NativeStatus::Trying => "Checking native version...",
                    _ => "Preparing your game...",
                };
                let (track, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width().min(360.0), 4.0),
                    Sense::hover(),
                );
                ui.painter().rect_filled(track, 2, RAISED);
                // Build steps have no percentage. Move a short highlight without implying progress.
                let phase = ui.input(|i| (i.time * 2.0).sin() as f32);
                let center = track.center() + Vec2::new(phase * track.width() * 0.35, 0.0);
                let bar =
                    Rect::from_center_size(center, Vec2::new(track.width() * 0.3, track.height()));
                ui.painter()
                    .rect_filled(bar, 2, super::profile_picker::Accent::Gold.color());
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
                    RichText::new(
                        "Play now to skip the wait. Optimizations apply on a later launch.",
                    )
                    .color(TEXT_SECONDARY),
                );
            }
            LaunchStage::Stopped { reason } => {
                ui.label(RichText::new("Couldn't finish preparing the game.").color(ALERT));
                ui.label("You can still play with Instant Play.");
                ui.collapsing("Details", |ui| {
                    ui.label(reason);
                });
            }
        }
        ui.add_space(16.0);
        ui.horizontal(|ui| {
            let stopped = matches!(launch.stage, LaunchStage::Stopped { .. });
            ui.add_space(
                ((ui.available_width() - if stopped { 260.0 } else { 166.0 }) * 0.5).max(0.0),
            );
            if secondary_button(ui, if stopped { "Back" } else { "Cancel" }).clicked() {
                commands.push(CouchCommand::CancelLaunch);
            }
            if stopped && secondary_button(ui, "Try Again").clicked() {
                commands.push(CouchCommand::RetryLaunch);
            }
            if primary_button(ui, "Play Now").clicked() {
                commands.push(CouchCommand::PlayOnDynamic);
            }
        });
    });
}

fn draw_library(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    hovering_file: bool,
    commands: &mut Vec<CouchCommand>,
) {
    let mut visible = filtered_indices(
        snapshot.games,
        &state.search_query,
        state.recent_only,
        state.favorites_only,
    );
    resolve_selection(snapshot.games, &visible, state);
    let selected = visible
        .get(state.selected)
        .map(|&index| &snapshot.games[index]);

    let body_height = ui.available_height();
    let width = ui.available_width();
    let columns = ((width / 147.).floor() as usize).clamp(2, 6);
    let card_gap = (width * 0.014).clamp(10., 26.);
    let card_w = (width - 2. * RING - card_gap * (columns - 1) as f32) / columns as f32;
    let card = Vec2::new(card_w, card_w * 0.68);
    let hero_height = (body_height * 0.59)
        .min(body_height - card.y - 170.)
        .max(140.);

    let mut hero_zone = FocusZone::new(FocusZoneId::HOME_HERO);
    let mut library_zone = FocusZone::new(FocusZoneId::HOME_LIBRARY);

    match selected {
        None => draw_drop_prompt(ui, Vec2::new(width, hero_height), hovering_file, commands),
        Some(game) => {
            draw_hero(
                ui,
                snapshot,
                game,
                state,
                hovering_file,
                Vec2::new(width, hero_height),
                &mut hero_zone,
                commands,
            );
        }
    }
    state.focus.register_zone(hero_zone);

    ui.add_space(10.0);
    let mut filter_changed = false;
    ui.horizontal(|ui| {
        ui.set_height(38.);
        ui.spacing_mut().item_spacing.x = if width < 750. { 3. } else { 10. };
        for (label, favorites, recent) in [
            ("All", false, false),
            ("Favorites", true, false),
            ("Recent", false, true),
        ] {
            let active = state.recent_only == recent && state.favorites_only == favorites;
            let response = filter_pill_response(ui, label, active);
            library_zone.register(response.id);
            if response.clicked() {
                state.recent_only = recent;
                state.favorites_only = favorites;
                filter_changed = true;
            }
        }
        let search = ui.add(
            egui::TextEdit::singleline(&mut state.search_query)
                .hint_text("Filter library…")
                .margin(egui::Margin::symmetric(11, 7))
                .desired_width((width * 0.19).clamp(90., 250.))
                .char_limit(SEARCH_CHAR_LIMIT),
        );
        library_zone.register_text_edit(search.id, true);
        filter_changed |= search.changed();
        if state.has_active_filter() {
            let clear = secondary_button(ui, "Clear");
            library_zone.register(clear.id);
            if clear.clicked() {
                state.clear_filter();
                filter_changed = true;
            }
            if width > 730. {
                ui.label(
                    RichText::new(format!("{} of {}", visible.len(), snapshot.games.len()))
                        .color(TEXT_MUTED),
                );
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().button_padding.x = 20.;
            let add_folder = secondary_button(ui, "Add Folder…");
            paint_icon(
                ui.painter(),
                Rect::from_center_size(
                    add_folder.rect.left_center() + Vec2::new(12., 0.),
                    Vec2::splat(14.),
                ),
                Icon::Plus,
                TEXT,
            );
            library_zone.register(add_folder.id);
            if add_folder.clicked() {
                commands.push(CouchCommand::AddLibraryFolder);
            }
            ui.spacing_mut().button_padding.x = 14.;
            let free_games = secondary_button(ui, "+ Free Games");
            library_zone.register(free_games.id);
            if free_games.clicked() {
                commands.push(CouchCommand::OpenFreeGames);
            }
            if snapshot.library_indexing && ui.available_width() > 145. {
                inline_building_pill(ui, "Indexing library…");
            }
            let n = snapshot
                .games
                .iter()
                .filter(|game| game.available && game.native.in_progress())
                .count();
            if n > 0 && ui.available_width() > 165. {
                inline_building_pill(
                    ui,
                    &format!("Optimizing {n} game{}…", if n == 1 { "" } else { "s" }),
                );
            }
        });
    });
    ui.add_space(8.);
    if filter_changed {
        visible = filtered_indices(
            snapshot.games,
            &state.search_query,
            state.recent_only,
            state.favorites_only,
        );
        resolve_selection(snapshot.games, &visible, state);
        ui.ctx().request_repaint();
    }
    if let Some(center) = &snapshot.build_center {
        if state.build_center_open {
            ui.add_space(8.0);
            draw_build_center(ui, center, commands);
            ui.add_space(6.0);
        }
    }
    if snapshot.games.is_empty() {
        state.focus.register_zone(library_zone);
        ui.label(RichText::new("No ROMs yet. Drop one above to begin.").color(TEXT_MUTED));
        return;
    }
    if visible.is_empty() {
        let message = if state.favorites_only && state.search_query.trim().is_empty() {
            "No favorite games yet."
        } else if state.recent_only && state.search_query.trim().is_empty() {
            "No recently played games yet."
        } else {
            "No matching games."
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(message).color(TEXT_MUTED));
            let show_all = secondary_button(ui, "Show All");
            library_zone.register(show_all.id);
            if show_all.clicked() {
                state.clear_filter();
                ui.ctx().request_repaint();
            }
        });
        state.focus.register_zone(library_zone);
        return;
    }

    let reveal = std::mem::take(&mut state.reveal_selected);
    let mut selected_card_rect: Option<Rect> = None;

    ui.add_space(RING);
    for (row, group) in visible.chunks(columns).enumerate() {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = card_gap;
            ui.add_space(RING);
            for (offset, &raw_index) in group.iter().enumerate() {
                let vis_index = row * columns + offset;
                let game = &snapshot.games[raw_index];
                ui.vertical(|ui| {
                    ui.set_width(card.x);
                    ui.spacing_mut().item_spacing.y = 4.0;
                    // Clickable but not focusable: the shelf has its own
                    // gamepad cursor, the titanium-ivory focus ring.
                    let (rect, response) = ui.allocate_exact_size(card, Sense::CLICK);
                    library_zone.register(response.id);
                    // Paint cover without redundant uppercase imprint so
                    // every card shows a single clean title below the art.
                    if game.custom_cover.is_some() {
                        paint_game_cover(
                            ui.ctx(),
                            ui.painter(),
                            rect,
                            &mut state.cover_cache,
                            game.id,
                            game.custom_cover,
                            game.content_hash,
                            "",
                        );
                    } else {
                        paint_cover(
                            ui.painter(),
                            rect,
                            cover_art(game.content_hash, game.title),
                            "",
                        );
                    }
                    if let Some(region) = infer_region_pill(game) {
                        paint_region_pill(ui.painter(), rect, region);
                    }
                    // Calm 3 px amber hairline along the bottom edge of compiling covers.
                    if game.native.in_progress() {
                        let bar = Rect::from_min_max(
                            egui::pos2(rect.left() + 2.0, rect.bottom() - 4.0),
                            egui::pos2(rect.right() - 2.0, rect.bottom() - 1.0),
                        );
                        ui.painter().rect_filled(bar, CornerRadius::same(2), RAISED);
                        let prog = Rect::from_min_size(
                            bar.min,
                            Vec2::new(bar.width() * 0.62, bar.height()),
                        );
                        ui.painter()
                            .rect_filled(prog, CornerRadius::same(2), BUILDING);
                    }

                    let is_selected = vis_index == state.selected;
                    if is_selected {
                        selected_card_rect = Some(rect.expand(3.0));
                    } else if response.hovered() {
                        ui.painter().rect_stroke(
                            rect.expand(2.0),
                            CornerRadius::same(11),
                            Stroke::new(1.5, HAIRLINE_STRONG),
                            StrokeKind::Outside,
                        );
                    }
                    if is_selected && reveal {
                        ui.scroll_to_rect(rect.expand(8.0), None);
                    }
                    if response.clicked() {
                        state.selected = vis_index;
                        let id = game.id.to_owned();
                        state.preferred_id = Some(id.clone());
                        state.active_id = Some(id);
                    }
                    if response.double_clicked() && game.available {
                        commands.push(CouchCommand::Play {
                            id: game.id.to_owned(),
                        });
                    }
                    ui.add_space(5.0);
                    let card_title = if game.favorite {
                        format!("★ {}", game.title)
                    } else {
                        game.title.to_owned()
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(card_title)
                                .font(if is_selected {
                                    ui_semibold(13.5)
                                } else {
                                    ui_medium(13.0)
                                })
                                .color(if is_selected { TEXT } else { TEXT_SECONDARY }),
                        )
                        .truncate(),
                    );
                    if !game.available {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            status_dot(ui, BUILDING);
                            ui.add(
                                egui::Label::new(
                                    RichText::new("Path unavailable")
                                        .font(ui_regular(11.5))
                                        .color(TEXT_MUTED),
                                )
                                .truncate(),
                            );
                        });
                    } else {
                        if let Some(tag) = game.disambiguator {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(shelf_metadata(tag))
                                        .font(ui_regular(11.5))
                                        .color(TEXT_MUTED),
                                )
                                .truncate(),
                            );
                        }
                        if game.duplicate_count > 0 {
                            let copies = format!("{} copies", game.duplicate_count + 1);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(copies)
                                        .font(ui_regular(11.5))
                                        .color(TEXT_MUTED),
                                )
                                .truncate(),
                            );
                        }
                        let pill = EngineStatusPill::for_home(
                            game.native,
                            game.native_elapsed,
                            snapshot.engine_unavailable_note,
                        );
                        if game.native.in_progress() {
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_secs(1));
                        }
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.spacing_mut().item_spacing.y = 4.0;
                            engine_status_pill(ui, &pill, true);
                            if game.native.can_compile() {
                                let build = compact_action_button(ui, BUILD_NATIVE);
                                if build.clicked() {
                                    commands.push(CouchCommand::CompileNative {
                                        id: game.id.to_owned(),
                                    });
                                }
                            }
                        });
                    }
                });
            }
        });
        ui.add_space(card_gap);
    }
    if let Some(target_rect) = selected_card_rect {
        let animated = state.animate_focus_ring(ui.ctx(), target_rect);
        ui.painter().rect_stroke(
            animated,
            CornerRadius::same(12),
            Stroke::new(2.0, FOCUS_RING),
            StrokeKind::Outside,
        );
    }
    state.focus.register_zone(library_zone);
}

fn shelf_metadata(detail: &str) -> String {
    detail
        .split(" / ")
        .map(save_label)
        .collect::<Vec<_>>()
        .join(" / ")
}

fn infer_region_pill(game: &CouchGame<'_>) -> Option<&'static str> {
    for source in [game.detail, game.disambiguator].into_iter().flatten() {
        let upper = source.to_ascii_uppercase();
        if upper.contains("USA") || upper.contains("NTSC-U") || upper.contains("(U)") {
            return Some("USA");
        }
        if upper.contains("JPN")
            || upper.contains("JAPAN")
            || upper.contains("NTSC-J")
            || upper.contains("(J)")
        {
            return Some("JPN");
        }
        if upper.contains("EUR")
            || upper.contains("EUROPE")
            || upper.contains("PAL")
            || upper.contains("(E)")
        {
            return Some("EUR");
        }
        // Check path/segment hints like `us/`, `jp/`, `eu/`.
        if upper.contains("US/") || upper.contains("/US") {
            return Some("USA");
        }
        if upper.contains("JP/") || upper.contains("/JP") {
            return Some("JPN");
        }
        if upper.contains("EU/") || upper.contains("/EU") {
            return Some("EUR");
        }
    }
    None
}

fn paint_region_pill(painter: &egui::Painter, card_rect: Rect, region: &str) {
    let galley = painter.layout_no_wrap(region.to_owned(), mono_medium(10.0), TEXT_SECONDARY);
    let size = Vec2::new(galley.size().x + 12.0, galley.size().y + 5.0);
    let pill = Rect::from_min_size(
        egui::pos2(card_rect.left() + 8.0, card_rect.top() + 8.0),
        size,
    );
    painter.rect(
        pill,
        CornerRadius::same(5),
        Color32::from_rgba_unmultiplied(10, 11, 15, 200),
        Stroke::new(1.0, HAIRLINE_STRONG),
        StrokeKind::Inside,
    );
    let pos = egui::Align2::CENTER_CENTER.align_size_within_rect(galley.size(), pill);
    painter.galley(pos.min, galley, TEXT_SECONDARY);
}

fn filter_pill_response(ui: &mut Ui, label: &str, active: bool) -> egui::Response {
    let fill = if active {
        Color32::from_rgb(0x25, 0x2B, 0x3A)
    } else {
        Color32::TRANSPARENT
    };
    let stroke = if active {
        Stroke::new(1.0, HAIRLINE_STRONG)
    } else {
        Stroke::NONE
    };
    let color = if active { TEXT } else { TEXT_MUTED };
    let response = ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(if active {
                    ui_semibold(12.5)
                } else {
                    ui_medium(12.5)
                })
                .color(color),
        )
        .fill(fill)
        .stroke(stroke)
        .min_size(Vec2::new(52., 32.))
        .corner_radius(CornerRadius::same(16)),
    );
    paint_focus_ring(ui, &response);
    response
}

fn inline_building_pill(ui: &mut Ui, text: &str) {
    egui::Frame::new()
        .fill(SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                status_dot(ui, BUILDING);
                ui.label(
                    RichText::new(text)
                        .font(ui_medium(12.0))
                        .color(TEXT_SECONDARY),
                );
                let (bar, _) = ui.allocate_exact_size(Vec2::new(34.0, 3.0), Sense::hover());
                ui.painter().rect_filled(bar, CornerRadius::same(2), RAISED);
                ui.painter().rect_filled(
                    Rect::from_min_size(bar.min, Vec2::new(bar.width() * 0.65, bar.height())),
                    CornerRadius::same(2),
                    BUILDING,
                );
            });
        });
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

fn draw_build_center(ui: &mut Ui, center: &BuildCenterUi<'_>, commands: &mut Vec<CouchCommand>) {
    card_frame()
        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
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
                let cache_text = format!(
                    "Cache footprint: {} across {} private build(s) (never auto-deleted)",
                    format_bytes(center.cache_total_bytes),
                    center.cache_entry_count
                );
                ui.label(
                    RichText::new(cache_text)
                        .font(ui_regular(12.0))
                        .color(TEXT_MUTED),
                );
                ui.label(RichText::new("/").font(ui_regular(12.0)).color(TEXT_MUTED));
                ui.label(
                    RichText::new(center.play_state_label)
                        .font(ui_regular(12.0))
                        .color(TEXT_MUTED),
                );
            });
            ui.horizontal_wrapped(|ui| {
                automatic_native_switch(ui, center.automatic, commands);
                if let Some(mut play_now) = center.play_while_building {
                    if ui
                        .checkbox(
                            &mut play_now,
                            RichText::new(
                                "Play while building (Instant Play now, Native Build after restart)",
                            )
                            .font(ui_regular(12.0))
                            .color(TEXT_MUTED),
                        )
                        .changed()
                    {
                        commands.push(CouchCommand::SetPlayWhileBuilding(play_now));
                    }
                }
            });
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
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(row.title).font(ui_semibold(13.0)).color(TEXT));
                    native_status(ui, row.status, false);
                    if let Some(pace) = row.pace_label {
                        ui.label(
                            RichText::new(format!("{} / {pace}", row.work_label))
                                .font(ui_regular(12.0))
                                .color(TEXT_MUTED),
                        );
                    }
                    let (trial_text, trial_color) = match row.trial {
                        BuildTrialUi::NotTested => ("Trial: pending".to_owned(), TEXT_MUTED),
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
                            .font(ui_regular(12.0))
                            .color(trial_color),
                    );
                    ui.label(
                        RichText::new(format!(
                            "Input: {} / Native: {} / {}",
                            row.time_to_input_label,
                            row.native_readiness_label,
                            format_bytes(row.cache_bytes)
                        ))
                        .font(mono_medium(11.5))
                        .color(TEXT_MUTED),
                    );
                    if row.can_retry && secondary_button(ui, "Retry").clicked() {
                        commands.push(CouchCommand::RetryNativeBuild {
                            id: row.id.to_owned(),
                        });
                    }
                    if row.can_stop && secondary_button(ui, STOP_NATIVE).clicked() {
                        commands.push(CouchCommand::StopNative {
                            id: row.id.to_owned(),
                        });
                    }
                });
                if let Some(reason) = row.failure_reason {
                    ui.label(
                        RichText::new(format!("Failure: {reason}"))
                            .font(ui_regular(12.0))
                            .color(ALERT),
                    );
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

#[allow(clippy::too_many_arguments)]
fn draw_hero(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    game: &CouchGame<'_>,
    state: &mut HomeState,
    hovering_file: bool,
    size: Vec2,
    hero_zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let compact = size.y < 220.;
    let width = (size.x * 0.66).max(458.).min(size.x);
    let height = if compact { 164. } else { 220. };
    let pos = rect.left_center() - Vec2::new(0., height * 0.5);
    let mut content = child_at(ui, Rect::from_min_size(pos, Vec2::new(width, height)));
    content.spacing_mut().item_spacing.y = if compact { 4. } else { 8. };
    if hovering_file {
        content.label(RichText::new("Release to add").color(FOCUS_RING));
    }
    let title_size = (size.x * 0.048).clamp(28., if compact { 36. } else { 68. });
    content.add(
        egui::Label::new(
            RichText::new(game.title)
                .font(display_font(title_size))
                .color(TEXT),
        )
        .truncate(),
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
    content.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        if let Some(detail) = game.detail {
            ui.add(
                egui::Label::new(
                    RichText::new(shelf_metadata(detail))
                        .font(ui_medium(14.))
                        .color(TEXT_SECONDARY),
                )
                .truncate(),
            );
        }
        engine_status_pill(ui, &engine_pill, false);
        if let Some(route) = game.launch_route.label() {
            let r = egui::Frame::new()
                .fill(SURFACE_ELEVATED)
                .corner_radius(14)
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(route)
                            .font(ui_medium(13.))
                            .color(TEXT_SECONDARY),
                    )
                })
                .response;
            if let Some(detail) = game.launch_route.detail() {
                r.on_hover_text(detail);
            }
        }
    });
    if let Some(note) = engine_pill.detail.as_deref() {
        let note_color = if engine_pill.tone == EnginePillTone::Failed {
            ALERT
        } else {
            TEXT_MUTED
        };
        content.add(
            egui::Label::new(RichText::new(note).font(ui_regular(12.0)).color(note_color))
                .truncate(),
        );
    }
    let id = || game.id.to_owned();
    if !game.available {
        content.label(
            RichText::new("Reconnect the drive or re-add this ROM to play.").color(TEXT_SECONDARY),
        );
        let repair = primary_button(&mut content, "Locate / Relink ROM...");
        hero_zone.register(repair.id);
        if repair.clicked() {
            commands.push(CouchCommand::RepairMissingRom { id: id() });
        }
        return;
    }

    content.add_space(if compact { 2. } else { 10. });
    content.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.;
        ui.spacing_mut().button_padding.x = 22.;
        let launch = primary_button(ui, "Quick Launch");
        paint_icon(
            ui.painter(),
            Rect::from_center_size(
                launch.rect.left_center() + Vec2::new(12., 0.),
                Vec2::splat(16.),
            ),
            Icon::Play,
            CANVAS,
        );
        hero_zone.register(launch.id);
        if launch.clicked() {
            commands.push(CouchCommand::Play { id: id() });
        }
        ui.spacing_mut().button_padding.x = 15.;
        let online = secondary_button(
            ui,
            if snapshot.room.is_some_and(|room| room.is_host) {
                "Use in Room"
            } else {
                "Play Online"
            },
        );
        hero_zone.register(online.id);
        if online.clicked() {
            if snapshot.room.is_some_and(|room| room.is_host) {
                commands.push(CouchCommand::HostOnline {
                    id: id(),
                    private: false,
                });
            }
            state.tab = HomeTab::Multiplayer;
        }
        if game.native.can_compile() {
            let build = secondary_button(ui, BUILD_NATIVE);
            hero_zone.register(build.id);
            if build.clicked() {
                commands.push(CouchCommand::CompileNative { id: id() });
            }
        }
        ui.spacing_mut().button_padding.x = 10.;
        let more = secondary_button(ui, "…").on_hover_text("Game actions");
        hero_zone.register(more.id);
        egui::Popup::menu(&more).show(|ui| {
            ui.set_min_width(192.);
            ui.spacing_mut().item_spacing.y = 4.;
            let mut action = |ui: &mut Ui, label: &str, command: CouchCommand| {
                let response = ui.button(label);
                if response.clicked() {
                    commands.push(command);
                    ui.close();
                }
                response
            };
            action(ui, "Cold Boot", CouchCommand::ColdBoot { id: id() });
            action(
                ui,
                "Change Cover Art…",
                CouchCommand::ChooseCustomCover { id: id() },
            );
            ui.add_enabled_ui(game.has_custom_cover, |ui| {
                action(
                    ui,
                    "Reset Cover",
                    CouchCommand::ClearCustomCover { id: id() },
                );
            });
            action(ui, "Manage Saves", CouchCommand::ManageSaves { id: id() });
            action(
                ui,
                "Show Save Files",
                CouchCommand::ShowSaveFiles { id: Some(id()) },
            );
            action(
                ui,
                if game.favorite {
                    "★ Favorite"
                } else {
                    "☆ Favorite"
                },
                CouchCommand::ToggleFavorite { id: id() },
            );
            ui.separator();
            if game.launch_route.can_play_dynamic_now() {
                let dynamic = action(ui, "Play Now", CouchCommand::PlayDynamic { id: id() });
                if dynamic.hovered() || dynamic.has_focus() {
                    dynamic.show_tooltip_text(
                        "Play now without waiting for the build. \
                         Restart the game to use it once it’s ready.",
                    );
                }
            }
            let mods = action(
                ui,
                "Mod Profile...",
                CouchCommand::ChooseModProfile { id: id() },
            );
            if mods.hovered() || mods.has_focus() {
                mods.show_tooltip_text("Preview your mods and play offline with separate saves.");
            }
            if game.native.can_compile() {
                action(ui, COMPILE_NATIVE, CouchCommand::CompileNative { id: id() });
            }
            if game.native.in_progress() {
                action(ui, STOP_NATIVE, CouchCommand::StopNative { id: id() });
            }
            let other = match game.native {
                NativeStatus::Ready => {
                    Some(("Switch to Instant Play", EngineMode::InstantPlay))
                }
                NativeStatus::Declined => Some(("Use Native", EngineMode::LocalNativeAot)),
                _ => None,
            };
            if let Some((label, mode)) = other {
                action(ui, label, CouchCommand::ChooseEngine { id: id(), mode });
            }
        });
    });
}

fn draw_multiplayer(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    ui.add_space(10.0);
    ui.label(
        RichText::new("Play Online")
            .font(display_font(34.0))
            .color(TEXT),
    );
    ui.add_space(18.0);
    if let Some(room) = &snapshot.room {
        return draw_lobby(
            ui,
            room,
            snapshot.chat,
            &mut state.chat_input,
            snapshot.glyph_set,
            &mut state.focus,
            commands,
        );
    }

    let mut mp_zone = FocusZone::new(FocusZoneId::HOME_MULTIPLAYER);

    if state.relay_url.is_empty() && !snapshot.relay_url.is_empty() {
        state.relay_url = snapshot.relay_url.to_owned();
    }

    // Identity
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.label(
            RichText::new("Your name")
                .font(ui_medium(12.5))
                .color(TEXT_MUTED),
        );
        let field = ui.add(
            egui::TextEdit::singleline(&mut state.player_name)
                .hint_text("Player")
                .margin(egui::Margin::symmetric(10, 6))
                .desired_width(170.0)
                .char_limit(NAME_CHAR_LIMIT),
        );
        mp_zone.register_text_edit(field.id, true);
        if field.changed() {
            commands.push(CouchCommand::SetPlayerName(state.player_name.clone()));
        }
    });

    ui.add_space(10.0);

    // Host card.
    elevated_card_frame().inner_margin(22).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let selected_game = state
            .active_id
            .as_deref()
            .and_then(|id| snapshot.games.iter().find(|game| game.id == id))
            .filter(|game| game.available);
        let Some(game) = selected_game else {
            ui.label(RichText::new("Host").font(display_font(20.0)).color(TEXT));
            let message = if snapshot.games.is_empty() {
                "Add a game to host a room."
            } else {
                "Choose a game in your Library to host a room."
            };
            ui.label(RichText::new(message).color(TEXT_MUTED));
            return;
        };
        ui.horizontal(|ui| {
            let (art, _) = ui.allocate_exact_size(Vec2::new(84.0, 54.0), Sense::hover());
            paint_game_cover(
                ui.ctx(),
                ui.painter(),
                art,
                &mut state.cover_cache,
                game.id,
                game.custom_cover,
                game.content_hash,
                "",
            );
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("Host")
                        .font(ui_medium(13.0))
                        .color(TEXT_SECONDARY),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(game.title)
                            .font(display_font(20.0))
                            .color(TEXT),
                    )
                    .truncate(),
                );
            });
        });
        ui.add_space(12.0);
        ui.horizontal_wrapped(|ui| {
            for (privacy, name) in [
                (RoomPrivacy::InviteOnly, "Invite Only"),
                (RoomPrivacy::Unlisted, "Unlisted"),
                (RoomPrivacy::Public, "Public"),
            ] {
                let choice = filter_pill_response(ui, name, state.privacy == privacy);
                mp_zone.register(choice.id);
                if choice.clicked() {
                    state.privacy = privacy;
                }
            }
            ui.add_space((ui.available_rect_before_wrap().width() - 118.0).max(0.0));
            let host = primary_button(ui, "Host Room");
            mp_zone.register(host.id);
            if host.clicked() {
                let id = game.id.to_owned();
                commands.push(match state.privacy {
                    RoomPrivacy::Public => CouchCommand::HostPublicRoom { id },
                    privacy => CouchCommand::HostOnline {
                        id,
                        private: privacy == RoomPrivacy::InviteOnly,
                    },
                });
            }
        });
        let description = match state.privacy {
            RoomPrivacy::InviteOnly => "Only people with the full invite link can join.",
            RoomPrivacy::Unlisted => {
                "Anyone with the code can join. Your room stays off the public list."
            }
            RoomPrivacy::Public => "Players with this game can find your room in Open Rooms.",
        };
        ui.add_space(4.0);
        ui.label(
            RichText::new(description)
                .font(ui_regular(13.0))
                .color(TEXT_SECONDARY),
        );
    });
    ui.add_space(14.0);

    // Join card.
    elevated_card_frame().inner_margin(22).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Join").font(display_font(20.0)).color(TEXT));
            ui.add_space((ui.available_rect_before_wrap().width() - 118.0).max(0.0));
            let browse = secondary_button(ui, "Open Rooms");
            mp_zone.register(browse.id);
            if browse.clicked() {
                commands.push(CouchCommand::OpenJoinModal);
            }
        });
        ui.label(
            RichText::new("Everyone needs their own copy of the game.")
                .font(ui_regular(13.0))
                .color(TEXT_SECONDARY),
        );
        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            let field = ui.add(
                egui::TextEdit::singleline(&mut state.join_code)
                    .layouter(&mut invite_layout)
                    .hint_text("Room code or link")
                    .margin(egui::Margin::symmetric(10, 7))
                    .desired_width((ui.available_rect_before_wrap().width() - 150.0).max(190.0))
                    .char_limit(JOIN_CHAR_LIMIT),
            );
            mp_zone.register_text_edit(field.id, true);
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let code = state.join_code.trim();
            let join = ui
                .add_enabled_ui(!code.is_empty(), |ui| primary_button(ui, "Join Room"))
                .inner;
            mp_zone.register_enabled(join.id, !code.is_empty());
            if (join.clicked() || enter) && !code.is_empty() {
                state.join_modal.input = code.to_owned();
                state.join_modal.last_preflight_input = code.to_owned();
                commands.push(CouchCommand::OpenJoinModal);
                commands.push(CouchCommand::RunInvitePreflight {
                    code: code.to_owned(),
                });
            }
        });
    });
    ui.add_space(14.0);
    let relay = ui.collapsing("Custom Relay (Advanced)", |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.add_space(8.0);
            ui.label(
                RichText::new("Relay")
                    .font(ui_medium(12.5))
                    .color(TEXT_MUTED),
            );
            let relay_field = ui.add(
                egui::TextEdit::singleline(&mut state.relay_url)
                    .hint_text(PRODUCTION_RELAY_URL)
                    .margin(egui::Margin::symmetric(10, 6))
                    .desired_width(230.0)
                    .char_limit(256),
            );
            mp_zone.register_text_edit(relay_field.id, true);
            if relay_field.changed() {
                let trimmed = state.relay_url.trim();
                if !trimmed.is_empty() {
                    commands.push(CouchCommand::SetRelayUrl(trimmed.to_owned()));
                }
            }
            let is_prod = state.relay_url.trim() == PRODUCTION_RELAY_URL;
            let is_local = state.relay_url.trim() == LOCAL_RELAY_URL;
            let prod_resp = filter_pill_response(ui, "Production", is_prod);
            mp_zone.register(prod_resp.id);
            if prod_resp.clicked() && !is_prod {
                state.relay_url = PRODUCTION_RELAY_URL.to_owned();
                commands.push(CouchCommand::SetRelayUrl(PRODUCTION_RELAY_URL.to_owned()));
            }
            let local_resp = filter_pill_response(ui, "Local", is_local);
            mp_zone.register(local_resp.id);
            if local_resp.clicked() && !is_local {
                state.relay_url = LOCAL_RELAY_URL.to_owned();
                commands.push(CouchCommand::SetRelayUrl(LOCAL_RELAY_URL.to_owned()));
            }
            let current = state.relay_url.trim();
            if !current.is_empty()
                && !current.starts_with("wss://")
                && !current.starts_with("ws://")
            {
                ui.label(
                    RichText::new("Use ws:// or wss://")
                        .font(ui_regular(12.0))
                        .color(ALERT),
                );
            }
        });
    });
    mp_zone.register(relay.header_response.id);
    state.focus.register_zone(mp_zone);
    false
}

fn draw_couch_bar(
    ui: &mut Ui,
    rect: Rect,
    snapshot: &CouchHomeSnapshot<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    let show_hints = rect.width() >= 1060.0;
    let ports_width = if show_hints {
        (rect.width() - 310.0).max(460.0)
    } else {
        rect.width()
    };
    let gap = 10.0;
    let slot_w = (ports_width - 3.0 * gap) / 4.0;
    for (index, port) in snapshot.ports.iter().enumerate() {
        let slot = Rect::from_min_size(
            egui::pos2(rect.left() + index as f32 * (slot_w + gap), rect.top()),
            Vec2::new(slot_w, rect.height()),
        );
        let mut content = child_at(ui, slot);
        content.horizontal_centered(|ui| {
            port_badge(ui, index, port);
            if port.occupant == PortOccupant::Empty {
                if secondary_button(ui, "Invite").clicked() {
                    commands.push(CouchCommand::InvitePort {
                        port: index as u8 + 1,
                    });
                }
            } else {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.add_space(5.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(port.name).font(ui_medium(12.5)).color(TEXT),
                        )
                        .truncate(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(port_status(port))
                                .font(ui_regular(11.0))
                                .color(TEXT_MUTED),
                        )
                        .truncate(),
                    );
                });
            }
        });
    }

    if show_hints {
        let hints_rect = Rect::from_min_max(
            egui::pos2(rect.left() + ports_width + 12.0, rect.top()),
            rect.max,
        );
        let mut hints = child_at(ui, hints_rect);
        hints.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let items = [
                UiActionHint::new(UiAction::Navigate, "Browse"),
                UiActionHint::new(UiAction::Select, "Play"),
                UiActionHint::new(UiAction::QuickMenu, "Quick Menu"),
            ];
            draw_footer_hint_bar(ui, snapshot.glyph_set, &items);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::couch::model::{InputGlyphSet, LaunchRoute, OpenRoomItem};
    use crate::couch::theme::apply_couch_theme;

    fn run_home_ui(
        ctx: &egui::Context,
        snap: &CouchHomeSnapshot<'_>,
        state: &mut HomeState,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Vec<CouchCommand>) {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(1440.0, 900.0),
            )),
            events,
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(1.0);
        let mut scale_mode = UiScaleMode::Desktop;
        let mut commands = Vec::new();
        let mut out = ctx.run_ui(raw, |ui| {
            draw_home(ui, snap, state, &mut scale_mode, false, None, &mut commands);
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

    fn find_label(out: &egui::FullOutput, text: &str) -> Option<egui::Pos2> {
        out.shapes.iter().find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(shape) if shape.galley.text() == text => {
                Some(shape.visual_bounding_rect().center())
            }
            _ => None,
        })
    }

    fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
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
    fn continue_playing_hero_defaults_to_continue_game_and_shows_open_rooms_chip() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let games = [
            CouchGame {
                id: "starlight",
                title: "Starlight Harbor",
                detail: Some("USA / Instant Play"),
                disambiguator: None,
                content_hash: "11",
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
                id: "alpenglow",
                title: "Alpenglow GP",
                detail: Some("JPN / Cached Native"),
                disambiguator: None,
                content_hash: "22",
                native: NativeStatus::Compiling,
                native_elapsed: None,
                recent: true,
                available: true,
                launch_route: LaunchRoute::CachedNative,
                favorite: false,
                duplicate_count: 0,
                custom_cover: None,
                has_custom_cover: false,
            },
        ];
        let open_rooms = [OpenRoomItem {
            code: "K7M4P2",
            game_title: "Alpenglow GP",
            host_name: "Elena",
            seated_count: 2,
            max_seats: 4,
            ping_ms: Some(24),
            region: Some("US-East"),
            library_match: true,
        }];
        let snap = CouchHomeSnapshot {
            games: &games,
            continue_game_id: Some("alpenglow"),
            open_rooms: &open_rooms,
            glyph_set: InputGlyphSet::KeyboardMouse,
            ..CouchHomeSnapshot::default()
        };
        let mut state = HomeState::default();
        let _ = run_home_ui(&ctx, &snap, &mut state, Vec::new());
        let (out, _) = run_home_ui(&ctx, &snap, &mut state, Vec::new());

        assert_eq!(state.active_id.as_deref(), Some("alpenglow"));
        assert!(find_label(&out, "Quick Launch").is_some());
        assert!(find_label(&out, "Play Online").is_some());
        assert!(find_label(&out, "1 Open Room Live").is_some());
        // Singular pluralization fix for 1 active native build!
        assert!(find_label(&out, "Optimizing 1 game…").is_some());
        assert!(find_label(&out, "Optimizing 1 games…").is_none());
        // Region pills rendered on cover rail.
        assert!(find_label(&out, "USA").is_some());
        assert!(find_label(&out, "JPN").is_some());
        // Zero duplicate uppercase cover title imprints!
        assert_eq!(text_occurrences(&out, "STARLIGHT HARBOR"), 0);
        assert_eq!(text_occurrences(&out, "ALPENGLOW GP"), 0);
        // Starlight Harbor appears exactly once (below its cover card).
        assert_eq!(text_occurrences(&out, "Starlight Harbor"), 1);

        // Clicking Open Rooms chip emits OpenJoinModal.
        let rooms_pos = find_label(&out, "1 Open Room Live").unwrap();
        let (_, cmds) = run_home_ui(&ctx, &snap, &mut state, click_events(rooms_pos));
        assert_eq!(cmds, [CouchCommand::OpenJoinModal]);

        // Focus zones registered for Hero and Library.
        let zone_ids: Vec<FocusZoneId> = state.focus.zones().iter().map(|z| z.id()).collect();
        assert!(zone_ids.contains(&FocusZoneId::HOME_HERO));
        assert!(zone_ids.contains(&FocusZoneId::HOME_LIBRARY));
    }
}

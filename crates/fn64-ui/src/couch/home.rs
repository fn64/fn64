//! The Obsidian Cinema Home view (Library Hero & Shelf, Multiplayer, Add ROM).

use std::time::Instant;

use egui::{Color32, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::cover::{
    cover_art, paint_cover, paint_game_cover, AmbientBackdropCache, CoverTextureCache,
};
use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::ftue::{self, FtueViewState};
use super::glyphs::{draw_footer_hint_bar, UiAction, UiActionHint};
use super::icons::{paint_icon, Icon};
use super::join_modal::{invite_layout, JoinModalState};
use super::logo::paint_app_mark;
use super::model::{
    save_label, BuildCenterUi, BuildTrialUi, CouchCommand, CouchGame, CouchHomeSnapshot,
    EngineMode, HomeTab, InvitePreflightUi, LaunchCard, LaunchRoute, LaunchStage,
    ModProfilePreviewUi, NativeStatus, PortOccupant, PreflightCheckStatus, LOCAL_RELAY_URL,
    PRODUCTION_RELAY_URL,
};
use super::room::draw_lobby;
use super::theme::{
    display_font, mono_medium, ui_medium, ui_regular, ui_semibold, UiScaleMode, ALERT, BUILDING,
    CANVAS, FOCUS_RING, HAIRLINE, HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT,
    TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{
    automatic_native_switch, card_frame, child_at, drop_zone, elevated_card_frame, hline,
    native_status, paint_focus_ring, port_badge, port_status, primary_button, secondary_button,
    status_dot, tab, COMPILE_NATIVE, STOP_NATIVE,
};

const TOP_BAR: f32 = 56.0;
const COUCH_BAR: f32 = 58.0;
const MARGIN: f32 = 28.0;
/// Room around the shelf for the selection ring.
const RING: f32 = 6.0;
const FOCUS_GLIDE_SECS: f32 = 0.14;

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
    /// Host rooms that a code alone does not open.
    pub private: bool,
    pub chat_input: String,
    /// Inline smart join bar input in the Library hero (`#1272`).
    pub inline_join_input: String,
    /// Last `continue_game_id` automatically applied on initial launch (`#1257`).
    applied_continue_id: Option<String>,
    /// Persistent state for the 3-step FTUE welcome view (`#1272`).
    pub ftue: FtueViewState,
    /// Persistent state for the Frictionless Join Room modal.
    pub join_modal: JoinModalState,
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
        let lerp_pos = |a: egui::Pos2, b: egui::Pos2| {
            egui::pos2(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
        };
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
) -> Vec<usize> {
    filtered_indices_all(games, query, recent_only, false)
}

fn filtered_indices_all(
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
pub(super) fn resolve_selection(
    games: &[CouchGame<'_>],
    visible: &[usize],
    state: &mut HomeState,
) {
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
    let visible = filtered_indices_all(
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
    if state.tab == HomeTab::Library {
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
        }
    }

    let top = Rect::from_min_size(screen.min, Vec2::new(screen.width(), TOP_BAR));
    let bottom = Rect::from_min_max(
        egui::pos2(
            screen.left(),
            (screen.bottom() - COUCH_BAR).max(top.bottom()),
        ),
        screen.max,
    );
    let pad_x = MARGIN.min(screen.width() * 0.035);
    let body = Rect::from_min_max(
        egui::pos2(screen.left(), top.bottom()),
        egui::pos2(screen.right(), bottom.top()),
    )
    .shrink2(Vec2::new(pad_x, 12.0));

    draw_top_bar(&mut child_at(ui, top), top, snapshot, state, scale_mode);
    hline(ui, screen, top.bottom());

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

    ui.painter()
        .rect_filled(bottom, CornerRadius::ZERO, Color32::from_rgba_unmultiplied(6, 7, 10, 235));
    hline(ui, screen, bottom.top());
    draw_couch_bar(
        ui,
        bottom.shrink2(Vec2::new(pad_x, 8.0)),
        snapshot,
        commands,
    );

    state.focus.ensure_valid_focus();
    ptt_held
}

fn draw_top_bar(
    ui: &mut Ui,
    rect: Rect,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    scale_mode: &mut UiScaleMode,
) {
    ui.set_min_size(rect.size());
    ui.horizontal_centered(|ui| {
        ui.add_space(20.0);
        let (mark, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
        paint_app_mark(ui.painter(), mark);
        ui.add_space(2.0);
        ui.label(RichText::new("fn64").font(display_font(19.0)).color(TEXT));
        ui.add_space(24.0);
        // Behind a waiting game there is no tab to see.
        ui.add_enabled_ui(snapshot.launch.is_none(), |ui| {
            for (value, label) in [
                (HomeTab::Library, "Library"),
                (HomeTab::Multiplayer, "Multiplayer"),
                (HomeTab::AddRom, "Add ROM"),
            ] {
                if tab(ui, label, state.tab == value) {
                    state.tab = value;
                }
                ui.add_space(10.0);
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(20.0);
            // Controller status pill: emit label then dot inside the outer right-to-left
            // top bar so the pill shrinks to content width while painting `● Name` left-to-right.
            egui::Frame::new()
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(16))
                .inner_margin(egui::Margin::symmetric(12, 5))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.add(
                            egui::Label::new(
                                RichText::new(snapshot.controller.unwrap_or("No controller"))
                                    .font(ui_medium(12.5))
                                    .color(if snapshot.controller.is_some() {
                                        TEXT_SECONDARY
                                    } else {
                                        TEXT_MUTED
                                    }),
                            )
                            .truncate(),
                        );
                        let dot_color = if snapshot.controller.is_some() {
                            READY
                        } else {
                            TEXT_MUTED
                        };
                        status_dot(ui, dot_color);
                    });
                });

            if rect.width() >= 900.0 {
                ui.add_space(8.0);
                let scale_btn = egui::Button::new(
                    RichText::new(scale_mode.label())
                        .font(mono_medium(11.0))
                        .color(TEXT_MUTED),
                )
                .fill(SURFACE)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(14));
                let scale = ui.add(scale_btn);
                paint_focus_ring(ui, &scale);
                if scale
                    .on_hover_text("Switch between Desktop (1.0×) and Couch TV (1.5×) scale")
                    .clicked()
                {
                    *scale_mode = scale_mode.toggled();
                    ui.ctx().request_repaint();
                }
            }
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
                "Receipt {} · Sim policy {} · Isolated offline dynamic runtime",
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

fn draw_launch(ui: &mut Ui, launch: &LaunchCard<'_>, commands: &mut Vec<CouchCommand>) {
    ui.add_space((ui.available_height() * 0.16).min(100.0));
    let cover = Vec2::new(132.0, 176.0_f32.min(ui.available_height() * 0.6));
    card_frame()
        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                let (art, _) = ui.allocate_exact_size(cover, Sense::hover());
                paint_cover(ui.painter(), art, cover_art("", launch.title), launch.title);
                ui.add_space(16.0);
                ui.vertical(|ui| match launch.stage {
                    LaunchStage::Building { step, elapsed } => {
                        let title = format!("Compiling native build for {}", launch.title);
                        ui.add(
                            egui::Label::new(
                                RichText::new(title).font(display_font(22.0)).color(TEXT),
                            )
                            .truncate(),
                        );
                        ui.horizontal(|ui| {
                            status_dot(ui, BUILDING);
                            ui.label(
                                RichText::new(step.label().unwrap_or("Starting…"))
                                    .font(ui_medium(13.5))
                                    .color(TEXT_SECONDARY),
                            );
                            let seconds = elapsed.as_secs();
                            let clock = format!("{}:{:02}", seconds / 60, seconds % 60);
                            ui.label(
                                RichText::new(clock)
                                    .font(mono_medium(12.5))
                                    .color(TEXT_MUTED),
                            );
                        });
                        // Calm 3 px building hairline indicator.
                        let (bar_rect, _) = ui.allocate_exact_size(
                            Vec2::new((ui.available_width() * 0.55).clamp(120.0, 260.0), 3.0),
                            Sense::hover(),
                        );
                        ui.painter()
                            .rect_filled(bar_rect, CornerRadius::same(2), RAISED);
                        let fill_rect = Rect::from_min_size(
                            bar_rect.min,
                            Vec2::new(bar_rect.width() * 0.55, bar_rect.height()),
                        );
                        ui.painter()
                            .rect_filled(fill_rect, CornerRadius::same(2), BUILDING);
                        let text = match step {
                            NativeStatus::TrialQueued => {
                                "The build is done. fn64 tests it once no other game is running, then starts it. Playing on Dynamic uses it after a restart."
                            }
                            _ => "The game starts when this is done. Playing on Dynamic now compiles beside play for a later restart (never switched mid-session).",
                        };
                        ui.label(RichText::new(text).color(TEXT_MUTED));
                        ui.add_space(8.0);
                        ui.horizontal_wrapped(|ui| {
                            if secondary_button(ui, "Cancel").clicked() {
                                commands.push(CouchCommand::CancelLaunch);
                            }
                            if primary_button(ui, "Play on Dynamic While Building").clicked() {
                                commands.push(CouchCommand::PlayOnDynamic);
                            }
                        });
                    }
                    LaunchStage::Stopped { reason } => {
                        let title = format!("No native build for {}", launch.title);
                        ui.add(
                            egui::Label::new(
                                RichText::new(title).font(display_font(22.0)).color(TEXT),
                            )
                            .truncate(),
                        );
                        ui.label(RichText::new(reason).color(ALERT));
                        let text = "You can still play it on the dynamic engine, which is slower.";
                        ui.label(RichText::new(text).color(TEXT_MUTED));
                        ui.add_space(8.0);
                        ui.horizontal_wrapped(|ui| {
                            if primary_button(ui, "Try Again").clicked() {
                                commands.push(CouchCommand::RetryLaunch);
                            }
                            if secondary_button(ui, "Play on Dynamic").clicked() {
                                commands.push(CouchCommand::PlayOnDynamic);
                            }
                            if secondary_button(ui, "Back").clicked() {
                                commands.push(CouchCommand::CancelLaunch);
                            }
                        });
                    }
                });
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
    let mut visible = filtered_indices_all(
        snapshot.games,
        &state.search_query,
        state.recent_only,
        state.favorites_only,
    );
    resolve_selection(snapshot.games, &visible, state);
    let selected = visible
        .get(state.selected)
        .map(|&index| &snapshot.games[index]);

    // Short windows shrink the hero and covers so the shelf stays on screen;
    // cinema desktop viewports (1080p+) scale 6 cards cleanly across the stage.
    let body_height = ui.available_height();
    let width = ui.available_width();
    let hero_height = (body_height * 0.36).clamp(152.0, 290.0);
    let max_card_h = (body_height - hero_height - 118.0).clamp(96.0, 380.0);
    let card_gap = 18.0;
    let ideal_w = ((width - 2.0 * RING - 5.0 * card_gap) / 6.0).clamp(132.0, 286.0);
    let card_h = (ideal_w * (4.0 / 3.0)).min(max_card_h);
    let card_w = (card_h * 0.75).max(96.0);
    let card = Vec2::new(card_w, card_h);

    let mut hero_zone = FocusZone::new(FocusZoneId::HOME_HERO);
    let mut library_zone = FocusZone::new(FocusZoneId::HOME_LIBRARY);

    match selected {
        None => draw_drop_prompt(ui, Vec2::new(width, hero_height), hovering_file, commands),
        Some(game) => {
            draw_obsidian_hero(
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
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(
            RichText::new("LIBRARY")
                .font(ui_semibold(13.0))
                .color(TEXT),
        );
        if !snapshot.games.is_empty() {
            let count_label = if state.has_active_filter() {
                format!("{} of {}", visible.len(), snapshot.games.len())
            } else {
                format!("{} titles", snapshot.games.len())
            };
            ui.label(
                RichText::new(count_label)
                    .font(ui_regular(12.0))
                    .color(TEXT_MUTED),
            );

            let all_active = !state.recent_only && !state.favorites_only;
            let all_resp = filter_pill_response(ui, "All", all_active);
            library_zone.register(all_resp.id);
            if all_resp.clicked() && !all_active {
                state.recent_only = false;
                state.favorites_only = false;
                filter_changed = true;
            }
            let recent_resp = filter_pill_response(ui, "Recent", state.recent_only);
            library_zone.register(recent_resp.id);
            if recent_resp.clicked() {
                state.recent_only = !state.recent_only;
                filter_changed = true;
            }
            // Quiet search input pill immediately after Recent so gamepad Tab
            // steps cleanly into and past Search without trapping focus.
            let search = ui.add(
                egui::TextEdit::singleline(&mut state.search_query)
                    .hint_text("Filter library…")
                    .margin(egui::Margin::symmetric(10, 4))
                    .desired_width(148.0)
                    .char_limit(SEARCH_CHAR_LIMIT),
            );
            library_zone.register_text_edit(search.id, true);
            if search.changed() {
                filter_changed = true;
            }
            let fav_resp = filter_pill_response(ui, "Favorites", state.favorites_only);
            library_zone.register(fav_resp.id);
            if fav_resp.clicked() {
                state.favorites_only = !state.favorites_only;
                filter_changed = true;
            }
            if state.has_active_filter() {
                let clear = ui.small_button("Clear");
                library_zone.register(clear.id);
                if clear.clicked() {
                    state.clear_filter();
                    filter_changed = true;
                }
            }
        }
        let add_folder = ui.small_button("Add Folder...");
        library_zone.register(add_folder.id);
        if add_folder.clicked() {
            commands.push(CouchCommand::AddLibraryFolder);
        }
        if snapshot.library_indexing {
            inline_building_pill(ui, "Indexing library…");
        }
        let count = |test: fn(NativeStatus<'_>) -> bool| {
            snapshot
                .games
                .iter()
                .filter(|game| game.available && test(game.native))
                .count()
        };
        let building = count(|status| status.in_progress());
        if building > 0 {
            let text = if building == 1 {
                "1 native build to go".to_owned()
            } else {
                format!("{building} native builds to go")
            };
            inline_building_pill(ui, &text);
        } else if count(|status| status == NativeStatus::InstantReady) > 1 {
            let compile_all = ui.small_button("Compile All Native");
            library_zone.register(compile_all.id);
            if compile_all.clicked() {
                commands.push(CouchCommand::CompileAllNative);
            }
        }
        automatic_native_switch(ui, snapshot.automatic_native, commands);
        if let Some(mut play_now) = snapshot.play_while_building {
            let label = RichText::new("Play while building")
                .font(ui_regular(12.0))
                .color(TEXT_MUTED);
            if ui
                .checkbox(&mut play_now, label)
                .on_hover_text(
                    "Start immediately on Dynamic on cold launches while native compiles in the background (applies after a restart).",
                )
                .changed()
            {
                commands.push(CouchCommand::SetPlayWhileBuilding(play_now));
            }
        }
        if let Some(center) = &snapshot.build_center {
            let label = if center.active_count > 0 {
                format!("Build Center ({})", center.active_count)
            } else {
                "Build Center".to_owned()
            };
            let bc_resp = filter_pill_response(ui, &label, state.build_center_open);
            library_zone.register(bc_resp.id);
            if bc_resp.clicked() {
                state.build_center_open = !state.build_center_open;
            }
        }
    });

    if filter_changed {
        visible = filtered_indices_all(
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
        ui.label(
            RichText::new("No ROMs yet. Drop one above to begin.")
                .color(TEXT_MUTED),
        );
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
            let show_all = ui.small_button("Show All");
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

    egui::ScrollArea::horizontal()
        .id_salt("fn64-couch-shelf")
        .show(ui, |ui| {
            ui.add_space(RING);
            ui.horizontal_top(|ui| {
                ui.add_space(RING);
                for (vis_index, &raw_index) in visible.iter().enumerate() {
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
                            ui.painter().rect_filled(prog, CornerRadius::same(2), BUILDING);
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
                            if !matches!(game.native, NativeStatus::Ready) {
                                native_status(ui, game.native, false);
                            }
                        }
                    });
                    ui.add_space(card_gap);
                }
            });
            if let Some(target_rect) = selected_card_rect {
                let animated = state.animate_focus_ring(ui.ctx(), target_rect);
                ui.painter().rect_stroke(
                    animated,
                    CornerRadius::same(12),
                    Stroke::new(2.0, FOCUS_RING),
                    StrokeKind::Outside,
                );
            }
            ui.add_space(6.0);
        });
    state.focus.register_zone(library_zone);
}

fn shelf_metadata(detail: &str) -> String {
    detail
        .split(" · ")
        .map(save_label)
        .collect::<Vec<_>>()
        .join(" · ")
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
                .font(if active { ui_semibold(12.5) } else { ui_medium(12.5) })
                .color(color),
        )
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(14)),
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

fn draw_build_center(
    ui: &mut Ui,
    center: &BuildCenterUi<'_>,
    commands: &mut Vec<CouchCommand>,
) {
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
                ui.label(RichText::new("·").font(ui_regular(12.0)).color(TEXT_MUTED));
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
                            RichText::new("Play while building (Dynamic now, native after restart)")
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
                            RichText::new(format!("{} · {pace}", row.work_label))
                                .font(ui_regular(12.0))
                                .color(TEXT_MUTED),
                        );
                    }
                    let (trial_text, trial_color) = match row.trial {
                        BuildTrialUi::NotTested => ("Trial: pending".to_owned(), TEXT_MUTED),
                        BuildTrialUi::Passed { fields, flat: false } => {
                            (format!("Trial: passed ({fields} fields)"), READY)
                        }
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
                            "Input: {} · Native: {} · {}",
                            row.time_to_input_label,
                            row.native_readiness_label,
                            format_bytes(row.cache_bytes)
                        ))
                        .font(mono_medium(11.5))
                        .color(TEXT_MUTED),
                    );
                    if row.can_retry && ui.small_button("Retry").clicked() {
                        commands.push(CouchCommand::RetryNativeBuild {
                            id: row.id.to_owned(),
                        });
                    }
                    if row.can_stop && ui.small_button(STOP_NATIVE).clicked() {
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
        Vec2::new((rect.width() - 24.0).max(80.0), 116.0_f32.min(rect.height())),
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
            RichText::new(".z64  .n64  .v64")
                .font(mono_medium(12.0))
                .color(TEXT_MUTED),
        );
        ui.add_space(8.0);
        if secondary_button(ui, "Open ROM...").clicked() {
            commands.push(CouchCommand::OpenRomDialog);
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_obsidian_hero(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    game: &CouchGame<'_>,
    state: &mut HomeState,
    hovering_file: bool,
    size: Vec2,
    hero_zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let hosting = snapshot.room.is_some_and(|room| room.is_host);
    let private = state.private;
    let is_continue = snapshot.continue_game_id == Some(game.id) && game.available;
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let wide = size.x >= 940.0;
    let right_width = if wide {
        (size.x * 0.36).clamp(280.0, 460.0)
    } else {
        (size.x * 0.32).clamp(180.0, 260.0)
    };
    let gap = 24.0;
    let left_rect = Rect::from_min_max(
        rect.min,
        egui::pos2((rect.right() - right_width - gap).max(rect.left() + 260.0), rect.bottom()),
    );
    let right_rect = Rect::from_min_max(
        egui::pos2(left_rect.right() + gap, rect.top()),
        rect.max,
    );

    // Left stage: clean unboxed cinema typography + primary actions.
    let mut content = child_at(ui, left_rect);
    content.spacing_mut().item_spacing.y = 6.0;
    content.add_space((size.y * 0.05).min(12.0));

    // Top metadata line (Continue Playing eyebrow `#1257` or launch route / native status).
    if is_continue {
        content.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            status_dot(ui, READY);
            ui.label(
                RichText::new("Continue Playing")
                    .font(ui_medium(12.5))
                    .color(TEXT_SECONDARY),
            );
            egui::Frame::new()
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, BUILDING.gamma_multiply(0.5)))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(8, 2))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Auto-Save Ready")
                            .font(ui_medium(11.0))
                            .color(BUILDING),
                    );
                });
            if let Some(route_label) = game.launch_route.label() {
                ui.label(
                    RichText::new(format!("· {route_label}"))
                        .font(ui_regular(12.0))
                        .color(TEXT_MUTED),
                );
            }
        });
    } else if let Some(route_label) = game.launch_route.label() {
        let dot_color = match game.launch_route {
            LaunchRoute::CachedNative => READY,
            LaunchRoute::FailedPrompt { .. } => ALERT,
            LaunchRoute::BuildAndWait
            | LaunchRoute::BuildingAndWait
            | LaunchRoute::TrialAndWait
            | LaunchRoute::InRoom => BUILDING,
            LaunchRoute::Dynamic { .. } | LaunchRoute::Unknown => TEXT_MUTED,
        };
        let label_color = match game.launch_route {
            LaunchRoute::FailedPrompt { .. } => ALERT,
            _ => TEXT_SECONDARY,
        };
        content.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            status_dot(ui, dot_color);
            let mut resp = ui.add(
                egui::Label::new(
                    RichText::new(route_label)
                        .font(ui_medium(12.5))
                        .color(label_color),
                )
                .truncate(),
            );
            if let Some(detail) = game.launch_route.detail() {
                let hover = match game.launch_route.background_note() {
                    Some(note) => format!("{detail} {note}"),
                    None => detail.to_owned(),
                };
                resp = resp.on_hover_text(hover);
                let _ = resp;
            }
        });
    } else if game.native.label().is_some() {
        native_status(&mut content, game.native, true);
    }

    // Hero title + quiet inline utility pills.
    let title_size = if size.y >= 240.0 {
        48.0
    } else if size.y >= 200.0 {
        36.0
    } else {
        26.0
    };
    content.horizontal_wrapped(|ui| {
        ui.add(
            egui::Label::new(
                RichText::new(game.title)
                    .font(display_font(title_size))
                    .color(TEXT),
            )
            .truncate(),
        );
    });

    // Subtitle: game detail + launch route detail.
    if let Some(detail) = game.detail {
        content.add(
            egui::Label::new(
                RichText::new(shelf_metadata(detail))
                    .font(ui_regular(13.5))
                    .color(TEXT_SECONDARY),
            )
            .truncate(),
        );
    }
    if let Some(detail) = game.launch_route.detail() {
        let hover = match game.launch_route.background_note() {
            Some(note) => format!("{detail} {note}"),
            None => detail.to_owned(),
        };
        content.add(
            egui::Label::new(
                RichText::new(hover)
                    .font(ui_regular(12.0))
                    .color(TEXT_MUTED),
            )
            .truncate(),
        );
    }

    if !game.available {
        content.horizontal(|ui| {
            status_dot(ui, BUILDING);
            ui.label(
                RichText::new("Path unavailable")
                    .font(ui_semibold(12.5))
                    .color(TEXT_SECONDARY),
            );
        });
        content.add(
            egui::Label::new(
                RichText::new("Reconnect the drive or re-add this ROM to play.")
                    .font(ui_regular(12.0))
                    .color(TEXT_MUTED),
            )
            .truncate(),
        );
        content.horizontal_wrapped(|ui| {
            let repair = primary_button(ui, "Locate / Relink ROM...");
            hero_zone.register(repair.id);
            if repair.clicked() {
                commands.push(CouchCommand::RepairMissingRom {
                    id: game.id.to_owned(),
                });
            }
            ui.add_enabled_ui(false, |ui| {
                let _ = primary_button(ui, "Play Now");
                let _ = secondary_button(ui, "Mod Profile...");
                let host = if hosting {
                    "Use in Room"
                } else {
                    "Host 4P Online"
                };
                let _ = secondary_button(ui, host);
            });
        });
    } else {
        content.add_space(4.0);
        // Primary action row: Play / Continue Playing, Host 4P Online, inline Smart Join bar.
        content.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let play_label = if is_continue {
                "Continue Playing"
            } else {
                "Play Now"
            };
            let play_resp = primary_button(ui, play_label);
            hero_zone.register(play_resp.id);
            if play_resp.clicked() {
                commands.push(CouchCommand::Play {
                    id: game.id.to_owned(),
                });
            }
            if game.launch_route.can_play_dynamic_now() {
                let dynamic = secondary_button(ui, "Play on Dynamic").on_hover_text(
                    "Play now without waiting for the build. Restart the game to use it once it’s ready.",
                );
                hero_zone.register(dynamic.id);
                if dynamic.clicked() {
                    commands.push(CouchCommand::PlayDynamic {
                        id: game.id.to_owned(),
                    });
                }
            }
            let host = if hosting {
                "Use in Room"
            } else {
                "Host 4P Online"
            };
            let host_resp = secondary_button(ui, host);
            hero_zone.register(host_resp.id);
            if host_resp.clicked() {
                commands.push(CouchCommand::HostOnline {
                    id: game.id.to_owned(),
                    private,
                });
            }
            if wide {
                let join_field = ui.add(
                    egui::TextEdit::singleline(&mut state.inline_join_input)
                        .layouter(&mut invite_layout)
                        .hint_text("Room code or invite link")
                        .margin(egui::Margin::symmetric(10, 6))
                        .desired_width(220.0)
                        .char_limit(JOIN_CHAR_LIMIT),
                );
                hero_zone.register_text_edit(join_field.id, true);
                let trimmed = state.inline_join_input.trim().to_owned();
                let submitted = join_field.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    && !trimmed.is_empty();
                let join_btn = ui
                    .add_enabled_ui(!trimmed.is_empty(), |ui| secondary_button(ui, "Join"))
                    .inner;
                hero_zone.register_enabled(join_btn.id, !trimmed.is_empty());
                if submitted || (join_btn.clicked() && !trimmed.is_empty()) {
                    state.join_modal.input = trimmed.clone();
                    state.join_modal.last_preflight_input.clear();
                    commands.push(CouchCommand::OpenJoinModal);
                    commands.push(CouchCommand::RunInvitePreflight { code: trimmed });
                }
            }
            let mod_resp = secondary_button(ui, "Mod Profile...").on_hover_text(
                "Preview your mods and play offline with separate saves.",
            );
            hero_zone.register(mod_resp.id);
            if mod_resp.clicked() {
                commands.push(CouchCommand::ChooseModProfile {
                    id: game.id.to_owned(),
                });
            }
        });

        // Quiet utility row (Open Rooms chip, favorite, opt-in cover hook, native controls).
        content.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let open_rooms_label = match snapshot.open_rooms.len() {
                0 => "Open Rooms".to_owned(),
                1 => "1 Open Room Live".to_owned(),
                n => format!("{n} Open Rooms Live"),
            };
            let open_rooms_btn = ui.add(
                egui::Button::new(
                    RichText::new(open_rooms_label)
                        .font(ui_medium(12.0))
                        .color(if snapshot.open_rooms.is_empty() {
                            TEXT_SECONDARY
                        } else {
                            READY
                        }),
                )
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(
                    1.0,
                    if snapshot.open_rooms.is_empty() {
                        HAIRLINE
                    } else {
                        READY.gamma_multiply(0.45)
                    },
                ))
                .corner_radius(CornerRadius::same(12)),
            );
            paint_focus_ring(ui, &open_rooms_btn);
            hero_zone.register(open_rooms_btn.id);
            if open_rooms_btn.clicked() {
                commands.push(CouchCommand::OpenJoinModal);
            }
            let fav_label = if game.favorite {
                "★ Favorite"
            } else {
                "☆ Favorite"
            };
            let fav_btn = ui.small_button(fav_label);
            hero_zone.register(fav_btn.id);
            if fav_btn.clicked() {
                commands.push(CouchCommand::ToggleFavorite {
                    id: game.id.to_owned(),
                });
            }
            let cover_btn = ui.small_button("Local Cover...");
            hero_zone.register(cover_btn.id);
            if cover_btn.clicked() {
                commands.push(CouchCommand::ChooseCustomCover {
                    id: game.id.to_owned(),
                });
            }
            if game.has_custom_cover {
                let reset_cover = ui.small_button("Reset Cover");
                hero_zone.register(reset_cover.id);
                if reset_cover.clicked() {
                    commands.push(CouchCommand::ClearCustomCover {
                        id: game.id.to_owned(),
                    });
                }
            }
            if game.native.can_compile() {
                let compile = ui.small_button(COMPILE_NATIVE);
                hero_zone.register(compile.id);
                if compile.clicked() {
                    commands.push(CouchCommand::CompileNative {
                        id: game.id.to_owned(),
                    });
                }
            }
            if game.native.in_progress() {
                let stop = ui.small_button(STOP_NATIVE);
                hero_zone.register(stop.id);
                if stop.clicked() {
                    commands.push(CouchCommand::StopNative {
                        id: game.id.to_owned(),
                    });
                }
            }
            let other = match game.native {
                NativeStatus::Ready => {
                    Some((EngineMode::InstantPlay.label(), EngineMode::InstantPlay))
                }
                NativeStatus::Declined => Some(("Use Native", EngineMode::LocalNativeAot)),
                _ => None,
            };
            if let Some((text, mode)) = other {
                let engine_btn = ui.small_button(text);
                hero_zone.register(engine_btn.id);
                if engine_btn.clicked() {
                    commands.push(CouchCommand::ChooseEngine {
                        id: game.id.to_owned(),
                        mode,
                    });
                }
            }
            if game.launch_route.label().is_some() && !matches!(game.native, NativeStatus::Ready) {
                native_status(ui, game.native, true);
            }
        });
    }

    // Right stage: sleek landscape hero cover plate + quiet ROM drop strip.
    let drop_h = 44.0_f32.min(right_rect.height() * 0.34);
    let art_rect = Rect::from_min_max(
        right_rect.min,
        egui::pos2(right_rect.right(), (right_rect.bottom() - drop_h - 8.0).max(right_rect.top() + 48.0)),
    );
    if game.custom_cover.is_some() {
        paint_game_cover(
            ui.ctx(),
            ui.painter(),
            art_rect,
            &mut state.cover_cache,
            game.id,
            game.custom_cover,
            game.content_hash,
            "",
        );
    } else {
        paint_cover(
            ui.painter(),
            art_rect,
            cover_art(game.content_hash, game.title),
            "",
        );
    }

    let strip_rect = Rect::from_min_max(
        egui::pos2(right_rect.left(), art_rect.bottom() + 8.0),
        right_rect.max,
    );
    drop_zone(ui, strip_rect, hovering_file);
    let mut strip_ui = child_at(ui, strip_rect.shrink2(Vec2::new(10.0, 4.0)));
    strip_ui.horizontal_centered(|ui| {
        let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
        paint_icon(
            ui.painter(),
            icon_rect,
            Icon::Plus,
            if hovering_file { FOCUS_RING } else { TEXT_MUTED },
        );
        let prompt = if hovering_file {
            "Release to add"
        } else {
            "Drop ROMs or a folder here"
        };
        ui.add(
            egui::Label::new(
                RichText::new(prompt)
                    .font(ui_regular(12.0))
                    .color(if hovering_file { TEXT } else { TEXT_MUTED }),
            )
            .truncate(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let open_btn = ui.small_button("Open ROM...");
            hero_zone.register(open_btn.id);
            if open_btn.clicked() {
                commands.push(CouchCommand::OpenRomDialog);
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
    ui.add_space(6.0);
    if let Some(room) = &snapshot.room {
        return draw_lobby(
            ui,
            room,
            snapshot.chat,
            &mut state.chat_input,
            snapshot.relay_url,
            snapshot.glyph_set,
            &mut state.focus,
            commands,
        );
    }

    let mut mp_zone = FocusZone::new(FocusZoneId("home.multiplayer"));

    if state.relay_url.is_empty() && !snapshot.relay_url.is_empty() {
        state.relay_url = snapshot.relay_url.to_owned();
    }

    // Identity & relay bar.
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

    ui.add_space(10.0);

    // Host card.
    elevated_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new("Host").font(display_font(18.0)).color(TEXT));
        let selected_game = state
            .active_id
            .as_deref()
            .and_then(|id| snapshot.games.iter().find(|game| game.id == id))
            .filter(|game| game.available);
        let Some(game) = selected_game else {
            let message = if snapshot.games.is_empty() {
                "Add a ROM to host a room."
            } else {
                "Select an available ROM in Library to host a room."
            };
            ui.label(RichText::new(message).color(TEXT_MUTED));
            return;
        };
        ui.label(
            RichText::new(game.title)
                .font(ui_medium(14.0))
                .color(TEXT_SECONDARY),
        );
        let privacy = ui.checkbox(
            &mut state.private,
            "Only people with the room link can join",
        );
        mp_zone.register(privacy.id);
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let host_btn = primary_button(ui, "Host 4P Online");
            mp_zone.register(host_btn.id);
            if host_btn.clicked() {
                commands.push(CouchCommand::HostOnline {
                    id: game.id.to_owned(),
                    private: state.private,
                });
            }
            if !state.private {
                let public = secondary_button(ui, "Host public room");
                mp_zone.register(public.id);
                if public.clicked() {
                    commands.push(CouchCommand::HostPublicRoom {
                        id: game.id.to_owned(),
                    });
                }
            }
        });
    });

    ui.add_space(10.0);

    // Join card.
    elevated_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Join").font(display_font(18.0)).color(TEXT));
            let browse = secondary_button(ui, "Open Rooms");
            mp_zone.register(browse.id);
            if browse.clicked() {
                commands.push(CouchCommand::OpenJoinModal);
            }
        });
        ui.label(
            RichText::new("Everyone needs their own copy of the game.")
                .font(ui_regular(12.5))
                .color(TEXT_MUTED),
        );
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let field = ui.add(
                egui::TextEdit::singleline(&mut state.join_code)
                    .layouter(&mut invite_layout)
                    .hint_text("Room code or link")
                    .margin(egui::Margin::symmetric(10, 7))
                    .desired_width(280.0)
                    .char_limit(JOIN_CHAR_LIMIT),
            );
            mp_zone.register_text_edit(field.id, true);
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let code = state.join_code.trim();
            let check = ui
                .add_enabled_ui(!code.is_empty(), |ui| {
                    secondary_button(ui, "Preflight Check")
                })
                .inner;
            mp_zone.register_enabled(check.id, !code.is_empty());
            if check.clicked() && !code.is_empty() {
                commands.push(CouchCommand::RunInvitePreflight {
                    code: code.to_owned(),
                });
            }
            let join = ui
                .add_enabled_ui(!code.is_empty(), |ui| primary_button(ui, "Join Room"))
                .inner;
            mp_zone.register_enabled(join.id, !code.is_empty());
            if (join.clicked() || enter) && !code.is_empty() {
                commands.push(CouchCommand::JoinRoom {
                    code: code.to_owned(),
                });
            }
        });
        if let Some(preflight) = &snapshot.invite_preflight {
            ui.add_space(10.0);
            draw_invite_preflight(
                ui,
                preflight,
                snapshot.relay_url,
                snapshot.custom_relay_confirmation,
                &mut state.join_modal.confirmed_custom_relay,
                &mut mp_zone,
                commands,
            );
        }
    });
    state.focus.register_zone(mp_zone);
    false
}

fn draw_invite_preflight(
    ui: &mut Ui,
    preflight: &InvitePreflightUi<'_>,
    configured_relay_url: &str,
    shell_custom_relay_confirmation: Option<&str>,
    confirmed_custom_relay: &mut Option<String>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let custom_relay_host: Option<String> = shell_custom_relay_confirmation
        .map(str::to_owned)
        .or_else(|| {
            let configured = configured_relay_url.trim();
            if configured.is_empty() {
                return None;
            }
            let target = preflight.relay_url.trim();
            if normalize_relay_authority(target) != normalize_relay_authority(configured) {
                Some(extract_relay_host_label(target))
            } else {
                None
            }
        });
    let custom_relay_unconfirmed = match custom_relay_host.as_deref() {
        Some(host) => {
            shell_custom_relay_confirmation.is_some()
                || confirmed_custom_relay
                    .as_deref()
                    .is_none_or(|c| !c.eq_ignore_ascii_case(host))
        }
        None => false,
    };

    card_frame()
        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("Invite Preflight · {}", preflight.invite_code))
                        .font(ui_semibold(14.0))
                        .color(TEXT),
                );
                ui.label(
                    RichText::new(preflight.relay_url)
                        .font(mono_medium(11.5))
                        .color(TEXT_MUTED),
                );
                let (badge, dot_color, text_color) = if preflight.busy {
                    ("Checking…", BUILDING, TEXT_SECONDARY)
                } else if custom_relay_unconfirmed {
                    ("Confirm custom relay", BUILDING, BUILDING)
                } else if preflight.ready_to_join {
                    ("Ready to join", READY, READY)
                } else {
                    ("Action required", ALERT, ALERT)
                };
                status_dot(ui, dot_color);
                ui.label(
                    RichText::new(badge)
                        .font(ui_semibold(12.0))
                        .color(text_color),
                );
            });
            if let Some(host) = custom_relay_host.as_deref() {
                ui.add_space(6.0);
                let confirmed = !custom_relay_unconfirmed;
                egui::Frame::new()
                    .fill(SURFACE_ELEVATED)
                    .stroke(Stroke::new(
                        1.2,
                        if confirmed {
                            READY.gamma_multiply(0.75)
                        } else {
                            BUILDING
                        },
                    ))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            status_dot(ui, if confirmed { READY } else { BUILDING });
                            ui.label(
                                RichText::new(if confirmed {
                                    "Custom Relay Confirmed"
                                } else {
                                    "Custom Relay"
                                })
                                .font(ui_semibold(12.5))
                                .color(if confirmed { READY } else { BUILDING }),
                            );
                            ui.label(RichText::new(host).font(mono_medium(11.5)).color(TEXT));
                        });
                        if !confirmed {
                            ui.label(
                                RichText::new(
                                    "Confirm only if you trust the operator running this non-default relay host.",
                                )
                                .font(ui_regular(11.5))
                                .color(TEXT_SECONDARY),
                            );
                            let confirm_btn = ui.add(
                                egui::Button::new(
                                    RichText::new("Confirm Custom Relay")
                                        .font(ui_semibold(12.0))
                                        .color(CANVAS),
                                )
                                .fill(BUILDING)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(8)),
                            );
                            paint_focus_ring(ui, &confirm_btn);
                            zone.register(confirm_btn.id);
                            if confirm_btn.clicked() {
                                *confirmed_custom_relay = Some(host.to_owned());
                                commands.push(CouchCommand::ConfirmCustomRelay(host.to_owned()));
                            }
                        }
                    });
            }
            if !preflight.host_save_disclosure.is_empty() {
                ui.label(
                    RichText::new(preflight.host_save_disclosure)
                        .font(ui_regular(12.0))
                        .color(TEXT_MUTED),
                );
            }
            ui.add_space(4.0);
            for check in preflight.checks {
                let (tag, color) = match check.status {
                    PreflightCheckStatus::Pass => ("PASS", READY),
                    PreflightCheckStatus::Pending => ("PENDING", TEXT_MUTED),
                    PreflightCheckStatus::Warning => ("WARN", BUILDING),
                    PreflightCheckStatus::Fail => ("FAIL", ALERT),
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(tag).font(mono_medium(11.5)).color(color));
                    ui.label(
                        RichText::new(check.label)
                            .font(ui_semibold(12.5))
                            .color(TEXT),
                    );
                    ui.label(
                        RichText::new(check.summary)
                            .font(ui_regular(12.0))
                            .color(TEXT_MUTED),
                    );
                });
                if let Some(remedy) = check.remedy {
                    ui.label(
                        RichText::new(format!("Remedy: {remedy}"))
                            .font(ui_regular(12.0))
                            .color(if check.status == PreflightCheckStatus::Fail {
                                ALERT
                            } else {
                                TEXT_SECONDARY
                            }),
                    );
                }
            }
            ui.add_space(6.0);
            let can_join =
                preflight.ready_to_join && !preflight.busy && !custom_relay_unconfirmed;
            ui.horizontal_wrapped(|ui| {
                let join = ui.add_enabled_ui(can_join, |ui| primary_button(ui, "Join Room Now"));
                zone.register_enabled(join.inner.id, can_join);
                if can_join && join.inner.clicked() {
                    commands.push(CouchCommand::ConfirmJoinAfterPreflight {
                        code: preflight.invite_code.to_owned(),
                    });
                }
                let recheck = ui
                    .add_enabled_ui(!preflight.busy, |ui| secondary_button(ui, "Re-check"))
                    .inner;
                zone.register_enabled(recheck.id, !preflight.busy);
                if recheck.clicked() {
                    commands.push(CouchCommand::RunInvitePreflight {
                        code: preflight.invite_code.to_owned(),
                    });
                }
                let dismiss = secondary_button(ui, "Dismiss");
                zone.register(dismiss.id);
                if dismiss.clicked() {
                    commands.push(CouchCommand::DismissInvitePreflight);
                }
            });
        });
}

fn normalize_relay_authority(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("wss://") {
        let auth = rest.split(['/', '?']).next().unwrap_or(rest);
        let auth = auth.strip_suffix(":443").unwrap_or(auth);
        format!("wss://{auth}")
    } else if let Some(rest) = lower.strip_prefix("ws://") {
        let auth = rest.split(['/', '?']).next().unwrap_or(rest);
        let auth = auth.strip_suffix(":80").unwrap_or(auth);
        format!("ws://{auth}")
    } else {
        lower
    }
}

fn extract_relay_host_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("wss://")
        .or_else(|| trimmed.strip_prefix("ws://"))
        .or_else(|| trimmed.strip_prefix("WSS://"))
        .or_else(|| trimmed.strip_prefix("WS://"))
        .unwrap_or(trimmed);
    rest.split(['/', '?'])
        .next()
        .unwrap_or(rest)
        .to_ascii_lowercase()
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
                if ui.small_button("Invite").clicked() {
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
                            RichText::new(port.name)
                                .font(ui_medium(12.5))
                                .color(TEXT),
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
    use crate::couch::model::{InputGlyphSet, OpenRoomItem};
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
                detail: Some("USA · Instant Play"),
                disambiguator: None,
                content_hash: "11",
                native: NativeStatus::Ready,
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
                detail: Some("JPN · Cached Native"),
                disambiguator: None,
                content_hash: "22",
                native: NativeStatus::Compiling,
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
        assert!(find_label(&out, "Continue Playing").is_some());
        assert!(find_label(&out, "Auto-Save Ready").is_some());
        assert!(find_label(&out, "1 Open Room Live").is_some());
        // Singular pluralization fix for 1 active native build!
        assert!(find_label(&out, "1 native build to go").is_some());
        assert!(find_label(&out, "1 native builds to go").is_none());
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

    #[test]
    fn multiplayer_preflight_blocks_join_room_now_until_custom_relay_is_confirmed() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut state = HomeState {
            tab: HomeTab::Multiplayer,
            ..HomeState::default()
        };
        let snap = CouchHomeSnapshot {
            relay_url: PRODUCTION_RELAY_URL,
            custom_relay_confirmation: Some("custom.example.com"),
            invite_preflight: Some(InvitePreflightUi {
                invite_code: "K7M4P2",
                relay_url: "wss://custom.example.com",
                busy: false,
                ready_to_join: true,
                host_save_disclosure: "Host save shared.",
                checks: &[],
            }),
            ..CouchHomeSnapshot::default()
        };

        let _ = run_home_ui(&ctx, &snap, &mut state, Vec::new());
        let (out, _) = run_home_ui(&ctx, &snap, &mut state, Vec::new());
        assert!(find_label(&out, "Custom Relay").is_some());
        assert!(find_label(&out, "Confirm Custom Relay").is_some());

        // Clicking Join Room Now while custom relay is unconfirmed emits nothing!
        let join_pos = find_label(&out, "Join Room Now").unwrap();
        let (_, cmds) = run_home_ui(&ctx, &snap, &mut state, click_events(join_pos));
        assert!(
            cmds.is_empty(),
            "Join Room Now must be blocked until custom relay is confirmed"
        );

        // Clicking Confirm Custom Relay emits ConfirmCustomRelay.
        let confirm_pos = find_label(&out, "Confirm Custom Relay").unwrap();
        let (_, cmds) = run_home_ui(&ctx, &snap, &mut state, click_events(confirm_pos));
        assert_eq!(
            cmds,
            [CouchCommand::ConfirmCustomRelay(
                "custom.example.com".into()
            )]
        );

        // Once shell clears custom_relay_confirmation, Join Room Now succeeds.
        let confirmed_snap = CouchHomeSnapshot {
            custom_relay_confirmation: None,
            ..snap
        };
        let (out2, _) = run_home_ui(&ctx, &confirmed_snap, &mut state, Vec::new());
        let join_pos2 = find_label(&out2, "Join Room Now").unwrap();
        let (_, cmds) = run_home_ui(&ctx, &confirmed_snap, &mut state, click_events(join_pos2));
        assert_eq!(
            cmds,
            [CouchCommand::ConfirmJoinAfterPreflight {
                code: "K7M4P2".into(),
            }]
        );
    }
}

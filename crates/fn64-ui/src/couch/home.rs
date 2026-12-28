//! The "Couch Console" home view.

use egui::{CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::cover::{cover_art, paint_cover};
use super::logo::paint_controller_port;
use super::model::{
    CouchCommand, CouchGame, CouchHomeSnapshot, EngineMode, HomeTab, LaunchCard, LaunchRoute,
    LaunchStage, NativeStatus, PortOccupant,
};
use super::room::draw_lobby;
use super::theme::{ALERT, AMBER, CANVAS, EMERALD, HAIRLINE, SURFACE, TEXT, TEXT_MUTED};
use super::widgets::{
    automatic_native_switch, card_frame, child_at, drop_zone, hline, native_status, port_badge,
    port_status, primary_button, tab, COMPILE_NATIVE, STOP_NATIVE,
};

const TOP_BAR: f32 = 60.0;
const COUCH_BAR: f32 = 76.0;
const MARGIN: f32 = 24.0;
const CARD: Vec2 = Vec2::new(132.0, 176.0);
/// Room around the shelf for the selection ring.
const RING: f32 = 6.0;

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
    /// Set when the selection moved without the pointer.
    pub reveal_selected: bool,
    pub join_code: String,
    pub player_name: String,
    /// Host rooms that a code alone does not open.
    pub private: bool,
    pub chat_input: String,
}

impl HomeState {
    pub(super) fn has_active_filter(&self) -> bool {
        self.recent_only || !self.search_query.trim().is_empty()
    }

    pub(super) fn clear_filter(&mut self) {
        self.search_query.clear();
        self.recent_only = false;
    }
}

/// Whether `game` matches the shelf's text query and Recent-only shortcut.
pub(super) fn matches_shelf_filter(
    game: &CouchGame<'_>,
    query: &str,
    recent_only: bool,
) -> bool {
    if recent_only && !game.recent {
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
    games
        .iter()
        .enumerate()
        .filter_map(|(index, game)| matches_shelf_filter(game, query, recent_only).then_some(index))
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

pub(super) fn draw_home(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    hovering_file: bool,
    notice: Option<&str>,
    commands: &mut Vec<CouchCommand>,
) {
    let screen = ui.ctx().content_rect();
    ui.painter().rect_filled(screen, CornerRadius::ZERO, CANVAS);
    let top = Rect::from_min_size(screen.min, Vec2::new(screen.width(), TOP_BAR));
    let bottom = Rect::from_min_max(
        egui::pos2(
            screen.left(),
            (screen.bottom() - COUCH_BAR).max(top.bottom()),
        ),
        screen.max,
    );
    let body = Rect::from_min_max(
        egui::pos2(screen.left(), top.bottom()),
        egui::pos2(screen.right(), bottom.top()),
    )
    .shrink2(Vec2::new(MARGIN.min(screen.width() * 0.04), 12.0));

    draw_top_bar(&mut child_at(ui, top), top, snapshot, state);
    hline(ui, screen, top.bottom());

    let mut body_ui = child_at(ui, body);
    egui::ScrollArea::vertical()
        .id_salt("fn64-couch-home")
        .auto_shrink([false, false])
        .show(&mut body_ui, |ui| {
            if let Some(error) = snapshot.error.or(notice) {
                ui.label(RichText::new(error).color(ALERT));
            }
            if let Some(status) = snapshot.status {
                ui.label(RichText::new(status).color(TEXT_MUTED));
            }
            if let Some(launch) = &snapshot.launch {
                draw_launch(ui, launch, commands);
                return;
            }
            match state.tab {
                HomeTab::Library => {
                    draw_library(ui, snapshot, state, hovering_file, commands);
                }
                HomeTab::Multiplayer => draw_multiplayer(ui, snapshot, state, commands),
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
        .rect_filled(bottom, CornerRadius::ZERO, SURFACE);
    hline(ui, screen, bottom.top());
    draw_couch_bar(
        ui,
        bottom.shrink2(Vec2::new(12.0, 10.0)),
        snapshot,
        commands,
    );
}

fn draw_top_bar(ui: &mut Ui, rect: Rect, snapshot: &CouchHomeSnapshot<'_>, state: &mut HomeState) {
    ui.set_min_size(rect.size());
    ui.horizontal_centered(|ui| {
        ui.add_space(16.0);
        let (mark, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
        paint_controller_port(ui.painter(), mark, TEXT, CANVAS);
        ui.label(RichText::new("fn64").heading().strong());
        ui.add_space(20.0);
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
                ui.add_space(6.0);
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(16.0);
            ui.add(
                egui::Label::new(
                    RichText::new(snapshot.controller.unwrap_or("No controller")).color(TEXT_MUTED),
                )
                .truncate(),
            );
            let (dot, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            let color = if snapshot.controller.is_some() {
                EMERALD
            } else {
                HAIRLINE
            };
            ui.painter().circle_filled(dot.center(), 4.0, color);
        });
    });
}

fn draw_launch(ui: &mut Ui, launch: &LaunchCard<'_>, commands: &mut Vec<CouchCommand>) {
    ui.add_space((ui.available_height() * 0.2).min(120.0));
    let cover = Vec2::new(CARD.x, CARD.y.min(ui.available_height() * 0.6));
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_top(|ui| {
            let (art, _) = ui.allocate_exact_size(cover, Sense::hover());
            paint_cover(ui.painter(), art, cover_art("", launch.title), launch.title);
            ui.add_space(12.0);
            ui.vertical(|ui| match launch.stage {
                LaunchStage::Building { step, elapsed } => {
                    let title = format!("Compiling native build for {}", launch.title);
                    ui.add(egui::Label::new(RichText::new(title).heading().strong()).truncate());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(step.label().unwrap_or("Starting…")).color(AMBER));
                        let seconds = elapsed.as_secs();
                        let clock = format!("{}:{:02}", seconds / 60, seconds % 60);
                        ui.label(RichText::new(clock).monospace().color(TEXT_MUTED));
                    });
                    let text = match step {
                        NativeStatus::TrialQueued => {
                            "The build is done. fn64 tests it once no other game is running, then starts it. Playing on Dynamic uses it after a restart."
                        }
                        _ => "The game starts when this is done. Playing on Dynamic now compiles beside play for a later restart (never switched mid-session).",
                    };
                    ui.label(RichText::new(text).color(TEXT_MUTED));
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Cancel").clicked() {
                            commands.push(CouchCommand::CancelLaunch);
                        }
                        if ui.button("Play on Dynamic While Building").clicked() {
                            commands.push(CouchCommand::PlayOnDynamic);
                        }
                    });
                }
                LaunchStage::Stopped { reason } => {
                    let title = format!("No native build for {}", launch.title);
                    ui.add(egui::Label::new(RichText::new(title).heading().strong()).truncate());
                    ui.label(RichText::new(reason).color(ALERT));
                    let text = "You can still play it on the dynamic engine, which is slower.";
                    ui.label(RichText::new(text).color(TEXT_MUTED));
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        if primary_button(ui, "Try Again").clicked() {
                            commands.push(CouchCommand::RetryLaunch);
                        }
                        if ui.button("Play on Dynamic").clicked() {
                            commands.push(CouchCommand::PlayOnDynamic);
                        }
                        if ui.button("Back").clicked() {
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
    let mut visible = filtered_indices(snapshot.games, &state.search_query, state.recent_only);
    resolve_selection(snapshot.games, &visible, state);
    let selected = visible
        .get(state.selected)
        .map(|&index| &snapshot.games[index]);
    // Short windows shrink the hero and covers so the shelf stays on screen.
    let body_height = ui.available_height();
    let hero_height = (body_height * 0.45).clamp(148.0, 210.0);
    let card_height = (body_height - hero_height - 92.0).clamp(96.0, CARD.y);
    let card = CARD * (card_height / CARD.y);
    let width = ui.available_width();
    match selected {
        None => draw_drop_prompt(ui, Vec2::new(width, hero_height), hovering_file, commands),
        Some(game) => {
            let gap = ui.spacing().item_spacing.x;
            let drop_width = ((width - gap) * 0.36).floor();
            ui.horizontal_top(|ui| {
                draw_drop_prompt(
                    ui,
                    Vec2::new(drop_width, hero_height),
                    hovering_file,
                    commands,
                );
                draw_hero(
                    ui,
                    game,
                    snapshot.room.is_some_and(|room| room.is_host),
                    state.private,
                    Vec2::new(width - drop_width - gap, hero_height),
                    commands,
                );
            });
        }
    }
    ui.add_space(6.0);
    let mut filter_changed = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new("LIBRARY").color(TEXT_MUTED).small().strong());
        if !snapshot.games.is_empty() {
            if ui.selectable_label(state.recent_only, "Recent").clicked() {
                state.recent_only = !state.recent_only;
                filter_changed = true;
            }
            let search = ui.add(
                egui::TextEdit::singleline(&mut state.search_query)
                    .hint_text("Filter library…")
                    .desired_width(148.0)
                    .char_limit(SEARCH_CHAR_LIMIT),
            );
            if search.changed() {
                filter_changed = true;
            }
            if state.has_active_filter() {
                let count_text = format!("{} of {}", visible.len(), snapshot.games.len());
                ui.label(RichText::new(count_text).small().color(TEXT_MUTED));
                if ui.small_button("Clear").clicked() {
                    state.clear_filter();
                    filter_changed = true;
                }
            }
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
            let text = format!("{building} native builds to go");
            ui.label(RichText::new(text).color(AMBER).small());
        } else if count(|status| status == NativeStatus::InstantReady) > 1
            && ui.small_button("Compile All Native").clicked()
        {
            commands.push(CouchCommand::CompileAllNative);
        }
        automatic_native_switch(ui, snapshot.automatic_native, commands);
    });
    if filter_changed {
        visible = filtered_indices(snapshot.games, &state.search_query, state.recent_only);
        resolve_selection(snapshot.games, &visible, state);
        ui.ctx().request_repaint();
    }
    if snapshot.games.is_empty() {
        ui.label(RichText::new("No ROMs yet. Drop one above to begin.").color(TEXT_MUTED));
        return;
    }
    if visible.is_empty() {
        let message = if state.recent_only && state.search_query.trim().is_empty() {
            "No recently played games yet."
        } else {
            "No matching games."
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(message).color(TEXT_MUTED));
            if ui.small_button("Show All").clicked() {
                state.clear_filter();
                ui.ctx().request_repaint();
            }
        });
        return;
    }
    let reveal = std::mem::take(&mut state.reveal_selected);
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
                        // Clickable but not focusable: the shelf has its own
                        // gamepad cursor, the amber ring.
                        let (rect, response) = ui.allocate_exact_size(card, Sense::CLICK);
                        paint_cover(
                            ui.painter(),
                            rect,
                            cover_art(game.content_hash, game.title),
                            game.title,
                        );
                        let is_selected = vis_index == state.selected;
                        if is_selected || response.hovered() {
                            let color = if is_selected { AMBER } else { TEXT_MUTED };
                            ui.painter().rect_stroke(
                                rect.expand(3.0),
                                CornerRadius::same(10),
                                Stroke::new(2.0, color),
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
                        ui.add(egui::Label::new(game.title).truncate());
                        if !game.available {
                            ui.add(
                                egui::Label::new(
                                    RichText::new("Path unavailable").small().color(AMBER),
                                )
                                .truncate(),
                            );
                        } else {
                            if let Some(tag) = game.disambiguator {
                                ui.add(
                                    egui::Label::new(RichText::new(tag).small().color(TEXT_MUTED))
                                        .truncate(),
                                );
                            }
                            native_status(ui, game.native, false);
                        }
                    });
                    ui.add_space(8.0);
                }
            });
            ui.add_space(6.0);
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
    let inner = Rect::from_center_size(rect.center(), Vec2::new(rect.width() - 24.0, 110.0));
    let mut content = child_at(ui, inner);
    content.vertical_centered(|ui| {
        let title = if hovering_file {
            "Release to add"
        } else {
            "Drop ROMs or a folder here"
        };
        ui.label(RichText::new(title).size(18.0).strong());
        ui.label(
            RichText::new(".z64  .n64  .v64")
                .monospace()
                .color(TEXT_MUTED),
        );
        ui.add_space(8.0);
        if ui.button("Open ROM...").clicked() {
            commands.push(CouchCommand::OpenRomDialog);
        }
    });
}

fn draw_hero(
    ui: &mut Ui,
    game: &CouchGame<'_>,
    hosting: bool,
    private: bool,
    size: Vec2,
    commands: &mut Vec<CouchCommand>,
) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect(
        rect,
        CornerRadius::same(12),
        SURFACE,
        Stroke::new(1.0, HAIRLINE),
        StrokeKind::Inside,
    );
    let inner = rect.shrink((rect.height() * 0.08).min(16.0));
    let art_size = Vec2::new(inner.height() * 0.75, inner.height());
    let art = Rect::from_min_size(inner.min, art_size);
    paint_cover(
        ui.painter(),
        art,
        cover_art(game.content_hash, game.title),
        game.title,
    );
    let text = Rect::from_min_max(egui::pos2(art.right() + 18.0, inner.top()), inner.max);
    let mut content = child_at(ui, text);
    content.spacing_mut().item_spacing.y = 4.0;
    content.add_space((inner.height() * 0.04).min(8.0));
    content.add(egui::Label::new(RichText::new(game.title).heading().strong()).truncate());
    if let Some(detail) = game.detail {
        content.add(egui::Label::new(RichText::new(detail).color(TEXT_MUTED)).truncate());
    }
    if !game.available {
        content.label(RichText::new("Path unavailable").small().strong().color(AMBER));
        content.add(
            egui::Label::new(
                RichText::new("Reconnect the drive or re-add this ROM to play.")
                    .small()
                    .color(TEXT_MUTED),
            )
            .truncate(),
        );
        content.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(false, |ui| {
                let _ = primary_button(ui, "Play Now");
                let host = if hosting {
                    "Use in Room"
                } else {
                    "Host 4P Online"
                };
                let _ = ui.button(host);
            });
        });
        return;
    }
    if let Some(route_label) = game.launch_route.label() {
        let route_color = match game.launch_route {
            LaunchRoute::CachedNative => EMERALD,
            LaunchRoute::FailedPrompt { .. } => ALERT,
            LaunchRoute::BuildAndWait
            | LaunchRoute::BuildingAndWait
            | LaunchRoute::TrialAndWait
            | LaunchRoute::InRoom => AMBER,
            LaunchRoute::Dynamic { .. } | LaunchRoute::Unknown => TEXT,
        };
        let mut route_line = content.add(
            egui::Label::new(RichText::new(route_label).small().strong().color(route_color))
                .truncate(),
        );
        if let Some(detail) = game.launch_route.detail() {
            let hover = match game.launch_route.background_note() {
                Some(note) => format!("{detail} {note}"),
                None => detail.to_owned(),
            };
            route_line = route_line.on_hover_text(hover.clone());
            let _ = route_line;
            content.add(
                egui::Label::new(RichText::new(hover).small().color(TEXT_MUTED)).truncate(),
            );
        }
    }
    content.horizontal(|ui| {
        if game.native.can_compile() && ui.small_button(COMPILE_NATIVE).clicked() {
            commands.push(CouchCommand::CompileNative {
                id: game.id.to_owned(),
            });
        }
        if game.native.in_progress() && ui.small_button(STOP_NATIVE).clicked() {
            commands.push(CouchCommand::StopNative {
                id: game.id.to_owned(),
            });
        }
        // Here too: a native version that crashes leaves no time in the game.
        let other = match game.native {
            NativeStatus::Ready => Some(("Use Instant Play", EngineMode::InstantPlay)),
            NativeStatus::Declined => Some(("Use Native", EngineMode::LocalNativeAot)),
            _ => None,
        };
        if let Some((text, mode)) = other {
            if ui.small_button(text).clicked() {
                commands.push(CouchCommand::ChooseEngine {
                    id: game.id.to_owned(),
                    mode,
                });
            }
        }
        native_status(ui, game.native, true);
    });
    content.horizontal_wrapped(|ui| {
        if primary_button(ui, "Play Now").clicked() {
            commands.push(CouchCommand::Play {
                id: game.id.to_owned(),
            });
        }
        if game.launch_route.can_play_dynamic_now() {
            let dynamic = ui
                .button("Play on Dynamic")
                .on_hover_text(
                    "Start on Dynamic now without waiting (--no-build-first); native build applies after a restart.",
                );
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
        if ui.button(host).clicked() {
            commands.push(CouchCommand::HostOnline {
                id: game.id.to_owned(),
                private,
            });
        }
    });
}

fn draw_multiplayer(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut HomeState,
    commands: &mut Vec<CouchCommand>,
) {
    ui.add_space(8.0);
    if let Some(room) = &snapshot.room {
        draw_lobby(ui, room, snapshot.chat, &mut state.chat_input, commands);
        return;
    }
    ui.horizontal(|ui| {
        ui.label(RichText::new("Your name").color(TEXT_MUTED));
        let field = ui.add(
            egui::TextEdit::singleline(&mut state.player_name)
                .hint_text("Player")
                .margin(egui::Margin::symmetric(10, 7))
                .desired_width(180.0)
                .char_limit(NAME_CHAR_LIMIT),
        );
        if field.changed() {
            commands.push(CouchCommand::SetPlayerName(state.player_name.clone()));
        }
    });
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new("Host").strong());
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
        ui.label(RichText::new(game.title).color(TEXT_MUTED));
        ui.checkbox(&mut state.private, "Only people with the room link can join");
        if primary_button(ui, "Host 4P Online").clicked() {
            commands.push(CouchCommand::HostOnline {
                id: game.id.to_owned(),
                private: state.private,
            });
        }
    });
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new("Join").strong());
        ui.label(
            RichText::new("Everyone needs their own copy of the game.")
                .small()
                .color(TEXT_MUTED),
        );
        ui.horizontal(|ui| {
            let field = ui.add(
                egui::TextEdit::singleline(&mut state.join_code)
                    .hint_text("Room code or link")
                    .margin(egui::Margin::symmetric(10, 7))
                    .desired_width(260.0)
                    .char_limit(JOIN_CHAR_LIMIT),
            );
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let code = state.join_code.trim();
            let join = ui.add_enabled(!code.is_empty(), egui::Button::new("Join Room"));
            if (join.clicked() || enter) && !code.is_empty() {
                commands.push(CouchCommand::JoinRoom {
                    code: code.to_owned(),
                });
            }
        });
    });
}

fn draw_couch_bar(
    ui: &mut Ui,
    rect: Rect,
    snapshot: &CouchHomeSnapshot<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    let gap = 10.0;
    let width = (rect.width() - 3.0 * gap) / 4.0;
    for (index, port) in snapshot.ports.iter().enumerate() {
        let slot = Rect::from_min_size(
            egui::pos2(rect.left() + index as f32 * (width + gap), rect.top()),
            Vec2::new(width, rect.height()),
        );
        let mut content = child_at(ui, slot);
        content.horizontal_centered(|ui| {
            port_badge(ui, index, port);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add_space(10.0);
                if port.occupant == PortOccupant::Empty {
                    if ui.button("Invite").clicked() {
                        commands.push(CouchCommand::InvitePort {
                            port: index as u8 + 1,
                        });
                    }
                } else {
                    ui.add(egui::Label::new(RichText::new(port.name).strong()).truncate());
                    ui.add(
                        egui::Label::new(
                            RichText::new(port_status(port)).small().color(TEXT_MUTED),
                        )
                        .truncate(),
                    );
                }
            });
        });
    }
}

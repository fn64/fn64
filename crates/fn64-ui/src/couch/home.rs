//! The "Couch Console" home view.

use egui::{CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::cover::{cover_art, paint_cover};
use super::logo::paint_controller_port;
use super::model::{
    CouchCommand, CouchGame, CouchHomeSnapshot, EngineMode, HomeTab, LaunchCard, LaunchStage,
    NativeStatus, PortOccupant,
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
    pub selected: usize,
    /// Set when the selection moved without the pointer.
    pub reveal_selected: bool,
    pub join_code: String,
    pub player_name: String,
    /// Host rooms that a code alone does not open.
    pub private: bool,
    pub chat_input: String,
}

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
                            "The build is done. fn64 tests it once no other game is running, then starts it."
                        }
                        _ => "The game starts when this is done. It is needed once, and again after an fn64 update.",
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
    let selected = snapshot.games.get(state.selected);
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
    ui.horizontal(|ui| {
        ui.label(RichText::new("LIBRARY").color(TEXT_MUTED).small().strong());
        let count = |test: fn(NativeStatus<'_>) -> bool| {
            snapshot
                .games
                .iter()
                .filter(|game| test(game.native))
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
    if snapshot.games.is_empty() {
        ui.label(RichText::new("No ROMs yet. Drop one above to begin.").color(TEXT_MUTED));
        return;
    }
    let reveal = std::mem::take(&mut state.reveal_selected);
    egui::ScrollArea::horizontal()
        .id_salt("fn64-couch-shelf")
        .show(ui, |ui| {
            ui.add_space(RING);
            ui.horizontal_top(|ui| {
                ui.add_space(RING);
                for (index, game) in snapshot.games.iter().enumerate() {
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
                        let is_selected = index == state.selected;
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
                            state.selected = index;
                        }
                        if response.double_clicked() {
                            commands.push(CouchCommand::Play {
                                id: game.id.to_owned(),
                            });
                        }
                        ui.add(egui::Label::new(game.title).truncate());
                        native_status(ui, game.native, false);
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
    content.add_space((inner.height() * 0.1).min(18.0));
    content.add(egui::Label::new(RichText::new(game.title).heading().strong()).truncate());
    if let Some(detail) = game.detail {
        content.add(egui::Label::new(RichText::new(detail).color(TEXT_MUTED)).truncate());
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
        let Some(game) = snapshot.games.get(state.selected) else {
            ui.label(RichText::new("Add a ROM to host a room.").color(TEXT_MUTED));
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

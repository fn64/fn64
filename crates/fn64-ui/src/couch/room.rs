//! Room views shared by the Multiplayer tab and the drawer.

use egui::{CornerRadius, RichText, Stroke, Ui};

use super::model::{
    ChatLine, CouchCommand, LinkQuality, MemberGame, RoomInfo, RoomMember, RoomNotice, RoomPhase,
};
use super::theme::{ALERT, AMBER, EMERALD, SURFACE, TEXT_MUTED};
use super::widgets::{card_frame, primary_button};

const CHAT_CHAR_LIMIT: usize = 280;
const LOBBY_CHAT_HEIGHT: f32 = 140.0;
/// Round trips a delay-based match hides well, and barely.
const GOOD_PING_MS: u32 = 90;
const FAIR_PING_MS: u32 = 180;

pub(super) fn link_indicator(ui: &mut Ui, link: LinkQuality) {
    let color = match link.ping_ms {
        ..=GOOD_PING_MS => EMERALD,
        ..=FAIR_PING_MS => AMBER,
        _ => ALERT,
    };
    let text = format!("Delay {} ms · Ping {} ms", link.delay_ms, link.ping_ms);
    ui.label(RichText::new(text).small().color(color));
}

/// What just ended or changed the match.
pub(super) fn notice_card(ui: &mut Ui, notice: RoomNotice<'_>) {
    let (color, title, detail) = match notice {
        RoomNotice::Desync { detail } => (ALERT, "Games went out of sync", detail),
        RoomNotice::RunnerGone { title, detail } => (AMBER, title, detail),
        RoomNotice::Refused { detail } => (AMBER, "The match did not start", detail),
    };
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, color))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().color(color));
            ui.label(detail);
        });
}

pub(super) fn chat_lines(ui: &mut Ui, id: &str, chat: &[ChatLine<'_>], height: f32) {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .max_height(height)
        .stick_to_bottom(true)
        .show(ui, |ui| {
            for line in chat {
                ui.horizontal_wrapped(|ui| {
                    if line.author.is_empty() {
                        ui.label(RichText::new(line.text).color(TEXT_MUTED));
                    } else {
                        ui.label(RichText::new(line.author).strong().color(EMERALD));
                        ui.label(line.text);
                    }
                });
            }
        });
}

pub(super) fn chat_composer(
    ui: &mut Ui,
    enabled: bool,
    input: &mut String,
    commands: &mut Vec<CouchCommand>,
) {
    let field = ui.add_enabled(
        enabled,
        egui::TextEdit::singleline(input)
            .hint_text("Message room...")
            .margin(egui::Margin::symmetric(10, 7))
            .desired_width(f32::INFINITY)
            .char_limit(CHAT_CHAR_LIMIT),
    );
    if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        let text = input.trim();
        if !text.is_empty() && enabled {
            commands.push(CouchCommand::SendChat(text.to_owned()));
            input.clear();
        }
        field.request_focus();
    }
}

/// The Multiplayer tab while in a room.
pub(super) fn draw_lobby(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    chat: &[ChatLine<'_>],
    chat_input: &mut String,
    commands: &mut Vec<CouchCommand>,
) {
    if let Some(notice) = room.notice {
        notice_card(ui, notice);
    }
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(room.code).monospace().size(24.0).color(AMBER));
            if ui.button("Copy Room Link").clicked() {
                commands.push(CouchCommand::CopyRoomLink);
            }
            if ui.button("Leave Room").clicked() {
                commands.push(CouchCommand::LeaveRoom);
            }
            if let Some(link) = room.link {
                link_indicator(ui, link);
            }
        });
        match room.game {
            Some(game) => ui.label(RichText::new(game).strong()),
            None if room.is_host => {
                ui.label(RichText::new("Pick a game in your library.").color(TEXT_MUTED))
            }
            None => ui.label(RichText::new("The host is picking a game.").color(TEXT_MUTED)),
        };
        ui.add_space(4.0);
        for port in 1..=4 {
            match room.members.iter().find(|member| member.seat == Some(port)) {
                Some(member) => member_row(ui, room, member, commands),
                None => empty_seat_row(ui, room, port, commands),
            }
        }
        for member in room.members.iter().filter(|member| member.seat.is_none()) {
            member_row(ui, room, member, commands);
        }
        ui.add_space(4.0);
        match_controls(ui, room, commands);
    });
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new("Room chat").strong());
        chat_lines(ui, "fn64-lobby-chat", chat, LOBBY_CHAT_HEIGHT);
        chat_composer(ui, true, chat_input, commands);
    });
}

fn seat_label(seat: Option<u8>) -> String {
    seat.map_or_else(|| "Watching".to_owned(), |port| format!("P{port}"))
}

fn empty_seat_row(ui: &mut Ui, room: &RoomInfo<'_>, port: u8, commands: &mut Vec<CouchCommand>) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("P{port}"))
                .monospace()
                .color(TEXT_MUTED),
        );
        ui.label(RichText::new("Open seat").color(TEXT_MUTED));
        if room.phase == RoomPhase::Lobby && ui.small_button(format!("Sit in P{port}")).clicked() {
            commands.push(CouchCommand::RequestSeat { seat: Some(port) });
        }
    });
}

fn member_row(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    member: &RoomMember<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(seat_label(member.seat)).monospace());
        ui.label(RichText::new(member.name).strong());
        let role = match (member.me, member.host) {
            (true, true) => Some("You · Host"),
            (true, false) => Some("You"),
            (false, true) => Some("Host"),
            (false, false) => None,
        };
        if let Some(role) = role {
            ui.label(RichText::new(role).small().color(TEXT_MUTED));
        }
        if room.game.is_some() {
            let (text, color) = match member.game {
                MemberGame::Checking => ("Checking…", TEXT_MUTED),
                MemberGame::Ready => ("Has game", EMERALD),
                MemberGame::DifferentVersion => ("Different version", ALERT),
                MemberGame::Missing => ("Missing game", ALERT),
            };
            ui.label(RichText::new(text).small().color(color));
        }
        if let Some(ping) = member.ping_ms {
            ui.label(
                RichText::new(format!("{ping} ms"))
                    .small()
                    .color(TEXT_MUTED),
            );
        }
        if room.phase != RoomPhase::Lobby {
            return;
        }
        if member.me && member.seat.is_some() && ui.small_button("Watch").clicked() {
            commands.push(CouchCommand::RequestSeat { seat: None });
        }
        if room.is_host && !member.me {
            // Seating someone where another sits swaps the two.
            for seat in (1..=4).filter(|&port| member.seat != Some(port)) {
                if ui.small_button(format!("→ P{seat}")).clicked() {
                    commands.push(CouchCommand::AssignSeat {
                        member: member.id,
                        seat: Some(seat),
                    });
                }
            }
        }
    });
}

fn match_controls(ui: &mut Ui, room: &RoomInfo<'_>, commands: &mut Vec<CouchCommand>) {
    let waiting = |ui: &mut Ui, text: &str| {
        ui.label(RichText::new(text).color(TEXT_MUTED));
    };
    match room.phase {
        RoomPhase::Lobby if room.is_host => {
            ui.horizontal_wrapped(|ui| {
                let start = ui.add_enabled_ui(room.start_block.is_none(), |ui| {
                    primary_button(ui, "Start Match")
                });
                if start.inner.clicked() {
                    commands.push(CouchCommand::StartMatch);
                }
                if let Some(reason) = room.start_block {
                    waiting(ui, reason);
                }
            });
        }
        RoomPhase::Lobby => waiting(ui, "Waiting for the host to start."),
        RoomPhase::Preparing => waiting(ui, "Starting everyone's game…"),
        RoomPhase::Playing => waiting(ui, "Match in progress."),
        RoomPhase::OthersPlaying => waiting(ui, "The others are playing."),
    }
    if room.phase != RoomPhase::Lobby {
        let (label, shown) = if room.is_host {
            ("End Match", true)
        } else {
            ("Leave Match", room.phase != RoomPhase::OthersPlaying)
        };
        if shown && ui.button(label).clicked() {
            commands.push(CouchCommand::EndMatch);
        }
    }
}

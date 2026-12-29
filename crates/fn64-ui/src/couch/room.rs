//! De-boxed Active 4P Online Room and shared room chat/notice controls.
//!
//! Generates privacy-preserving shareable links (`https://fn64.app/join/<CODE>#key=<KEY>`
//! or `fn64://join/<CODE>#key=<KEY>&relay=...`, never `?key=`), registers every
//! interactive lobby control with [`FocusZone`] / [`FocusGraph`], and renders
//! single-device-pure dynamic glyphs via [`InputGlyphSet`].

use egui::{CornerRadius, RichText, Sense, Stroke, Ui, Vec2};

use super::cover::{cover_art, paint_cover};
use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::glyphs::{paint_glyph_cap, UiAction};
use super::model::{
    ChatLine, CouchCommand, InputGlyphSet, LinkQuality, MemberGame, RoomInfo, RoomMember,
    RoomNotice, RoomPhase, PRODUCTION_RELAY_URL,
    VoiceModeChoice, VoiceState,
};
use super::theme::{
    display_font, mono_medium, mono_semibold, ui_medium, ui_regular, ui_semibold, ALERT, AMBER, BUILDING, EMERALD,
    CANVAS, FOCUS_RING, HAIRLINE, HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT,
    TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{keycap, paint_focus_ring, primary_button, secondary_button, status_dot};

pub(super) fn pad_talk_id() -> egui::Id {
    egui::Id::new("fn64-pad-talk-target")
}

pub(super) fn talk_held(button: &egui::Response) -> bool {
    let focused = button.has_focus() && button.enabled();
    let pad = button.ctx.data_mut(|data| {
        let target = data.get_temp::<Option<egui::Id>>(pad_talk_id()).flatten();
        if target != Some(button.id) {
            return false;
        }
        if !focused {
            data.remove::<Option<egui::Id>>(pad_talk_id());
        }
        focused
    });
    pad || (button.is_pointer_button_down_on() && button.enabled())
}

const CHAT_CHAR_LIMIT: usize = 280;
const LOBBY_CHAT_HEIGHT: f32 = 220.0;
/// Round trips a delay-based match hides well, and barely.
const GOOD_PING_MS: u32 = 90;
const FAIR_PING_MS: u32 = 180;

/// Format a shareable room invite link with fragment-only secret privacy
/// (`#key=` NEVER `?key=`).
///
/// Uses `https://fn64.app/join/<CODE>#key=<KEY>` for the default relay
/// (normalizing optional `:443` port and trailing `/`) and
/// `fn64://join/<CODE>#key=<KEY>&relay=<encoded>` for custom/local relays.
pub fn format_shareable_room_link(
    code: &str,
    join_key: Option<&str>,
    relay_url: Option<&str>,
) -> String {
    let code = code.trim().to_ascii_uppercase();
    let custom_relay = relay_url
        .map(str::trim)
        .filter(|url| !url.is_empty() && !is_default_production_relay(url));
    let mut link = if custom_relay.is_some() {
        format!("fn64://join/{code}")
    } else {
        format!("https://fn64.app/join/{code}")
    };
    let mut first = true;
    if let Some(key) = join_key.map(str::trim).filter(|k| !k.is_empty()) {
        link.push('#');
        link.push_str("key=");
        link.push_str(key);
        first = false;
    }
    if let Some(relay) = custom_relay {
        link.push(if first { '#' } else { '&' });
        link.push_str("relay=");
        link.push_str(&percent_encode_component(relay));
    }
    link
}

fn is_default_production_relay(url: &str) -> bool {
    let trimmed = url.trim().trim_end_matches('/');
    trimmed.eq_ignore_ascii_case(PRODUCTION_RELAY_URL)
        || trimmed.eq_ignore_ascii_case("wss://relay.fn64.app:443")
}

fn percent_encode_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[(byte >> 4) as usize]));
            out.push(char::from(HEX[(byte & 0x0F) as usize]));
        }
    }
    out
}

pub(super) fn link_indicator(ui: &mut Ui, link: LinkQuality) {
    let dot_color = match link.ping_ms {
        ..=GOOD_PING_MS => READY,
        91..=FAIR_PING_MS => BUILDING,
        _ => ALERT,
    };
    let text = format!("Delay {} ms · Ping {} ms", link.delay_ms, link.ping_ms);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        status_dot(ui, dot_color);
        ui.label(
            RichText::new(text)
                .font(mono_medium(12.0))
                .color(TEXT_SECONDARY),
        );
    });
}

/// What just ended or changed the match.
pub(super) fn notice_card(ui: &mut Ui, notice: RoomNotice<'_>) {
    let (accent, title, detail) = match notice {
        RoomNotice::Desync { detail } => (ALERT, "Games went out of sync", detail),
        RoomNotice::RunnerGone { title, detail } => (BUILDING, title, detail),
        RoomNotice::Refused { detail } => (BUILDING, "The match did not start", detail),
    };
    egui::Frame::new()
        .fill(SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, accent.gamma_multiply(0.7)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                status_dot(ui, accent);
                ui.label(
                    RichText::new(title)
                        .font(ui_semibold(13.0))
                        .color(if accent == ALERT { ALERT } else { TEXT }),
                );
            });
            ui.label(
                RichText::new(detail)
                    .font(ui_regular(12.5))
                    .color(TEXT_SECONDARY),
            );
        });
}

pub(super) fn chat_lines(ui: &mut Ui, id: &str, chat: &[ChatLine<'_>], height: f32) {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .max_height(height)
        .stick_to_bottom(true)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            for line in chat {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if line.author.is_empty() {
                        ui.label(
                            RichText::new(line.text)
                                .font(ui_regular(13.0))
                                .color(TEXT_MUTED),
                        );
                    } else {
                        ui.label(
                            RichText::new(line.author)
                                .font(ui_semibold(13.0))
                                .color(TEXT),
                        );
                        ui.label(
                            RichText::new(line.text)
                                .font(ui_regular(13.0))
                                .color(TEXT_SECONDARY),
                        );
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
) -> egui::Response {
    let field = ui.add_enabled(
        enabled,
        egui::TextEdit::singleline(input)
            .hint_text("Message room...")
            .margin(egui::Margin::symmetric(12, 8))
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
    field
}

/// De-boxed Full-Stage Active 4P Online Room:
/// 4 spacious horizontal seat tiles (`P1–P4`), hero 6-char room code +
/// `Copy Room Link`, non-boxed Room Chat rail, and Match Setup + `Start Match`.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_lobby(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    chat: &[ChatLine<'_>],
    chat_input: &mut String,
    relay_url: &str,
    glyph_set: InputGlyphSet,
    focus: &mut FocusGraph,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut ptt_held = false;
    let mut zone = FocusZone::new(FocusZoneId("room.lobby"));

    if let Some(notice) = room.notice {
        notice_card(ui, notice);
        ui.add_space(10.0);
    }

    let preview_link = format_shareable_room_link(
        room.code,
        None,
        (!relay_url.trim().is_empty()).then_some(relay_url),
    );

    // 1. De-boxed Room Header: Game cover + title + readiness left, Code + actions right.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        let game_title = room.game.unwrap_or("Room Lobby");
        let (thumb_rect, _) = ui.allocate_exact_size(Vec2::splat(48.0), Sense::hover());
        paint_cover(ui.painter(), thumb_rect, cover_art("", game_title), "");

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.horizontal_wrapped(|ui| {
                match room.game {
                    Some(game) => {
                        ui.label(RichText::new(game).font(display_font(26.0)).color(TEXT));
                    }
                    None if room.is_host => {
                        ui.label(
                            RichText::new("Pick a game in your library.")
                                .font(display_font(22.0))
                                .color(TEXT_MUTED),
                        );
                    }
                    None => {
                        ui.label(
                            RichText::new("The host is picking a game.")
                                .font(display_font(22.0))
                                .color(TEXT_MUTED),
                        );
                    }
                }
                let phase_pill = match room.phase {
                    RoomPhase::Lobby if room.start_block.is_none() && room.game.is_some() => {
                        Some(("Ready to Start", READY))
                    }
                    RoomPhase::Preparing => Some(("Preparing Match…", BUILDING)),
                    RoomPhase::Playing => Some(("Match Live", READY)),
                    RoomPhase::OthersPlaying => Some(("Spectating", TEXT_SECONDARY)),
                    _ => None,
                };
                if let Some((label, dot_color)) = phase_pill {
                    egui::Frame::new()
                        .fill(SURFACE_ELEVATED)
                        .stroke(Stroke::new(1.0, HAIRLINE))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(egui::Margin::symmetric(10, 3))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                status_dot(ui, dot_color);
                                ui.label(
                                    RichText::new(label)
                                        .font(ui_medium(12.0))
                                        .color(TEXT_SECONDARY),
                                );
                            });
                        });
                }
            });
            if let Some(link) = room.link {
                link_indicator(ui, link);
            }
        });

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let leave_btn = secondary_button(ui, "Leave Room");
            zone.register(leave_btn.id);
            if leave_btn.clicked() {
                commands.push(CouchCommand::LeaveRoom);
            }
            let copy_btn = secondary_button(ui, "Copy Room Link").on_hover_text(format!(
                "Copies shareable link ({preview_link}) — private key stays in #key= fragment."
            ));
            zone.register(copy_btn.id);
            if copy_btn.clicked() {
                commands.push(CouchCommand::CopyRoomLink);
            }
            // Emit code then "Code" inside the right-to-left header so the badge
            // shrinks tightly to content while reading `Code  K7M4P2` left-to-right.
            egui::Frame::new()
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(14, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            RichText::new(room.code)
                                .font(mono_semibold(20.0))
                                .color(TEXT),
                        );
                        ui.label(
                            RichText::new("Code")
                                .font(ui_regular(12.0))
                                .color(TEXT_MUTED),
                        );
                    });
                });
        });
    });
    if room.muted_by_host() {
        ui.label(RichText::new("Chat and voice muted by host").color(ALERT));
    }
    if let Some(voice) = room.voice {
        ptt_held = draw_lobby_voice_bar(ui, room, voice, &mut zone, commands);
    }

    ui.add_space(16.0);

    // 2. 4-Column Horizontal Seat Tile Grid (P1–P4).
    let avail_w = ui.available_width();
    let seat_gap = 12.0;
    let cols = if avail_w >= 820.0 { 4 } else { 2 };
    let tile_w = ((avail_w - seat_gap * (cols as f32 - 1.0)) / cols as f32)
        .floor()
        .max(150.0);

    for row_start in (1..=4).step_by(cols) {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = seat_gap;
            for port in row_start..(row_start + cols).min(5) {
                let port = port as u8;
                match room.members.iter().find(|member| member.seat == Some(port)) {
                    Some(member) => {
                        draw_seat_tile(ui, tile_w, port, room, member, &mut zone, commands)
                    }
                    None => draw_empty_seat_tile(ui, tile_w, port, room, &mut zone, commands),
                }
            }
        });
        if cols < 4 && row_start == 1 {
            ui.add_space(seat_gap);
        }
    }

    ui.add_space(18.0);

    // 3. Bottom Split Stage: Left ~64% De-Boxed Room Chat, Right ~36% Match Setup & Start Match.
    let spectators: Vec<&RoomMember<'_>> = room
        .members
        .iter()
        .filter(|member| member.seat.is_none())
        .collect();
    let seated_count = room
        .members
        .iter()
        .filter(|member| member.seat.is_some())
        .count();

    if avail_w >= 780.0 {
        let split_gap = 24.0;
        let right_w = (avail_w * 0.34).clamp(260.0, 380.0);
        let left_w = (avail_w - right_w - split_gap).max(320.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = split_gap;
            ui.vertical(|ui| {
                ui.set_width(left_w);
                draw_room_chat_stage(ui, room, chat, chat_input, &mut zone, commands);
            });
            ui.vertical(|ui| {
                ui.set_width(right_w);
                draw_match_setup_column(
                    ui,
                    room,
                    seated_count,
                    &spectators,
                    glyph_set,
                    &mut zone,
                    commands,
                );
            });
        });
    } else {
        draw_match_setup_column(
            ui,
            room,
            seated_count,
            &spectators,
            glyph_set,
            &mut zone,
            commands,
        );
        ui.add_space(12.0);
        draw_room_chat_stage(ui, room, chat, chat_input, &mut zone, commands);
    }

    focus.register_zone(zone);
    ptt_held
}

pub(super) fn paint_speaking_dot(ui: &mut Ui, speaking: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    let color = if speaking { EMERALD } else { HAIRLINE };
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

fn draw_lobby_voice_bar(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    voice: VoiceState<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut ptt_held = false;
    ui.horizontal_wrapped(|ui| {
        paint_speaking_dot(ui, voice.local_speaking);
        ui.label(RichText::new("Voice").small().strong().color(TEXT_MUTED));
        ptt_held = voice_controls(
            ui,
            Some(room),
            voice.muted,
            voice.deafened,
            Some(zone),
            commands,
        );
        if room.phase == RoomPhase::Lobby {
            let selected = voice.input_device.unwrap_or("Default mic");
            let combo_id = ui.make_persistent_id("fn64-voice-input-device");
            let was_open_id = combo_id.with("was_open");
            let was_open = ui.data(|data| data.get_temp::<bool>(was_open_id).unwrap_or(false));
            let mut is_open = false;
            let device = egui::ComboBox::from_id_salt("fn64-voice-input-device")
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    is_open = true;
                    if ui
                        .selectable_label(voice.input_device.is_none(), "Default mic")
                        .clicked()
                    {
                        commands.push(CouchCommand::SetVoiceInputDevice(None));
                    }
                    for &device in voice.input_devices {
                        let is_selected = voice.input_device == Some(device);
                        if ui.selectable_label(is_selected, device).clicked() {
                            commands.push(CouchCommand::SetVoiceInputDevice(Some(
                                device.to_owned(),
                            )));
                        }
                    }
                    ui.separator();
                    if ui.selectable_label(false, "Refresh microphones").clicked() {
                        commands.push(CouchCommand::RefreshVoiceInputDevices);
                    }
                });
            zone.register(device.response.id);
            if is_open && !was_open {
                commands.push(CouchCommand::RefreshVoiceInputDevices);
            }
            ui.data_mut(|data| data.insert_temp(was_open_id, is_open));
        }
    });
    if let Some(status) = voice.status {
        ui.label(RichText::new(status).small().color(AMBER));
    }
    ptt_held
}

fn room_button(
    ui: &mut Ui,
    zone: &mut Option<&mut FocusZone>,
    enabled: bool,
    button: egui::Button<'_>,
) -> egui::Response {
    let response = ui.add_enabled(enabled, button);
    paint_focus_ring(ui, &response);
    if let Some(zone) = zone {
        zone.register_enabled(response.id, response.enabled());
    }
    response
}

fn voice_button(label: &str, active: bool) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).font(ui_medium(12.0)).color(if active {
        CANVAS
    } else {
        TEXT_SECONDARY
    }))
    .fill(if active { TEXT } else { SURFACE_ELEVATED })
    .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
    .corner_radius(CornerRadius::same(8))
    .min_size(Vec2::new(0.0, 24.0))
}

pub(super) fn voice_controls(
    ui: &mut Ui,
    room: Option<&RoomInfo<'_>>,
    muted: bool,
    deafened: bool,
    mut zone: Option<&mut FocusZone>,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    ui.spacing_mut().button_padding = Vec2::new(6.0, 3.0);
    ui.spacing_mut().item_spacing.x = 5.0;
    let mic = room_button(ui, &mut zone, true, voice_button("Mute Mic", muted));
    if mic.clicked() {
        commands.push(CouchCommand::SetMuted(!muted));
    }
    let deafen = room_button(ui, &mut zone, true, voice_button("Deafen", deafened));
    if deafen.clicked() {
        commands.push(CouchCommand::SetDeafened(!deafened));
    }
    let voice = room.and_then(|room| room.voice);
    let open = voice.is_some_and(|voice| voice.mode == VoiceModeChoice::OpenMic);
    if voice.is_some() {
        let mode = room_button(ui, &mut zone, true, voice_button("Open Mic", open));
        if mode.clicked() {
            commands.push(CouchCommand::SetVoiceMode(if open {
                VoiceModeChoice::PushToTalk
            } else {
                VoiceModeChoice::OpenMic
            }));
        }
    }
    let ptt = room_button(
        ui,
        &mut zone,
        room.is_some_and(|room| !room.muted_by_host()) && !open && !muted && !deafened,
        voice_button("PTT", voice.is_some_and(|v| v.ptt_active)).sense(Sense::click_and_drag()),
    );
    talk_held(&ptt)
}

pub(super) fn member_controls(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    member: &RoomMember<'_>,
    mut zone: Option<&mut FocusZone>,
    commands: &mut Vec<CouchCommand>,
) {
    if let Some(voice) = room.voice {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            ui.spacing_mut().button_padding = Vec2::new(5.0, 2.0);
            let peer = voice.peer(member.id);
            if member.me {
                paint_speaking_dot(ui, voice.local_speaking);
                return;
            }
            paint_speaking_dot(ui, peer.speaking);
            let label = if peer.muted {
                "Unmute Peer"
            } else {
                "Mute Peer"
            };
            let mute = room_button(
                ui,
                &mut zone,
                true,
                voice_button(label, peer.muted).min_size(Vec2::new(90.0, 24.0)),
            );
            if mute.clicked() {
                commands.push(CouchCommand::SetPeerVoiceMuted {
                    member: member.id,
                    muted: !peer.muted,
                });
            }
            let quieter = room_button(
                ui,
                &mut zone,
                true,
                egui::Button::new(RichText::new("-").font(mono_medium(11.0)))
                    .min_size(Vec2::splat(24.0)),
            );
            ui.add_sized(
                [36.0, 24.0],
                egui::Label::new(
                    RichText::new(format!("{}%", peer.volume_pct))
                        .font(mono_medium(11.0))
                        .color(TEXT_SECONDARY),
                ),
            );
            let louder = room_button(
                ui,
                &mut zone,
                true,
                egui::Button::new(RichText::new("+").font(mono_medium(11.0)))
                    .min_size(Vec2::splat(24.0)),
            );
            if quieter.clicked() || louder.clicked() {
                commands.push(CouchCommand::SetPeerVoiceVolumePercent {
                    member: member.id,
                    volume_pct: if quieter.clicked() {
                        peer.volume_pct.saturating_sub(25)
                    } else {
                        (peer.volume_pct + 25).min(200)
                    },
                });
            }
        });
    }
    if !room.is_host || member.me || member.host {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        ui.spacing_mut().button_padding = Vec2::new(6.0, 4.0);
        let label = if member.chat_muted {
            "Unmute Room"
        } else {
            "Mute Room"
        };
        let mute = room_button(
            ui,
            &mut zone,
            true,
            egui::Button::new(RichText::new(label).font(ui_medium(12.0))),
        )
        .on_hover_text("Control this member’s chat and voice for everyone in the room");
        if mute.clicked() {
            commands.push(CouchCommand::SetPeerChatMuted {
                member: member.id,
                muted: !member.chat_muted,
            });
        }
        let kick = room_button(
            ui,
            &mut zone,
            true,
            egui::Button::new(RichText::new("Kick").font(ui_medium(12.0)).color(ALERT)),
        );
        if kick.clicked() {
            commands.push(CouchCommand::KickPeer { member: member.id });
        }
        let confirm_id = ui.make_persistent_id(("ban", room.code, member.id, member.name));
        let now = ui.input(|input| input.time);
        let armed = ui.data(|d| {
            d.get_temp::<f64>(confirm_id)
                .is_some_and(|until| now < until)
        });
        let ban = room_button(
            ui,
            &mut zone,
            true,
            egui::Button::new(
                RichText::new(if armed { "Confirm Ban" } else { "Ban" })
                    .font(ui_medium(12.0))
                    .color(ALERT),
            ),
        );
        if ban.clicked() && !armed {
            ui.data_mut(|d| d.insert_temp(confirm_id, now + 4.0));
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(4));
        } else if ban.clicked() || ban.clicked_elsewhere() {
            ui.data_mut(|d| d.remove::<f64>(confirm_id));
            if ban.clicked() {
                commands.push(CouchCommand::BanPeer { member: member.id });
            }
        }
    });
}

fn draw_seat_tile(
    ui: &mut Ui,
    width: f32,
    port: u8,
    room: &RoomInfo<'_>,
    member: &RoomMember<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    // Frame adds 2×14 inner margin + 2×1 stroke = 30 px total horizontal overhead.
    let inner_w = (width - 30.0).max(0.0);
    egui::Frame::new()
        .fill(SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.set_min_height(112.0);
                ui.spacing_mut().item_spacing.y = 8.0;

                // Top row: P1..P4 keycap + aligned ping readout.
                ui.horizontal(|ui| {
                    keycap(ui, &format!("P{port}"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let ping_text = match member.ping_ms {
                            Some(ping) => format!("{ping} ms"),
                            None if member.me => "Local".to_owned(),
                            None => "—".to_owned(),
                        };
                        ui.label(
                            RichText::new(ping_text)
                                .font(mono_medium(12.0))
                                .color(TEXT_MUTED),
                        );
                    });
                });

                // Name & role.
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(
                        RichText::new(member.name)
                            .font(display_font(19.0))
                            .color(TEXT),
                    );
                    let role = match (member.me, member.host) {
                        (true, true) => Some("You · Host"),
                        (true, false) => Some("You"),
                        (false, true) => Some("Host"),
                        (false, false) => None,
                    };
                    if let Some(role) = role {
                        ui.label(
                            RichText::new(role)
                                .font(ui_regular(12.0))
                                .color(TEXT_MUTED),
                        );
                    }
                });

                // Game readiness row.
                if room.game.is_some() {
                    let (text, dot_color, text_color) = match member.game {
                        MemberGame::Checking => ("Checking…", TEXT_MUTED, TEXT_MUTED),
                        MemberGame::Ready => ("Has game", READY, TEXT_SECONDARY),
                        MemberGame::DifferentVersion => ("Different version", ALERT, ALERT),
                        MemberGame::Missing => ("Missing game", ALERT, ALERT),
                    };
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        status_dot(ui, dot_color);
                        ui.label(
                            RichText::new(text)
                                .font(ui_regular(12.5))
                                .color(text_color),
                        );
                    });
                }

                member_controls(ui, room, member, Some(zone), commands);
                // Lobby seat controls (real shipped actions only).
                if room.phase == RoomPhase::Lobby {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        if member.me && member.seat.is_some() {
                            let watch = ui.small_button("Watch");
                            zone.register(watch.id);
                            if watch.clicked() {
                                commands.push(CouchCommand::RequestSeat { seat: None });
                            }
                        }
                        if room.is_host && !member.me {
                            for seat in (1..=4).filter(|&p| member.seat != Some(p)) {
                                let assign = ui.small_button(format!("→ P{seat}"));
                                zone.register(assign.id);
                                if assign.clicked() {
                                    commands.push(CouchCommand::AssignSeat {
                                        member: member.id,
                                        seat: Some(seat),
                                    });
                                }
                            }
                        }
                    });
                }
            });
        });
}

fn draw_empty_seat_tile(
    ui: &mut Ui,
    width: f32,
    port: u8,
    room: &RoomInfo<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    // Frame adds 2×14 inner margin + 2×1 stroke = 30 px total horizontal overhead.
    let inner_w = (width - 30.0).max(0.0);
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.set_min_height(112.0);
                ui.spacing_mut().item_spacing.y = 8.0;

                ui.horizontal(|ui| {
                    keycap(ui, &format!("P{port}"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new("Open")
                                .font(mono_medium(12.0))
                                .color(TEXT_MUTED),
                        );
                    });
                });
                ui.label(
                    RichText::new("Open seat")
                        .font(display_font(17.0))
                        .color(TEXT_MUTED),
                );
                if room.phase == RoomPhase::Lobby {
                    let sit = ui.small_button(format!("Sit in P{port}"));
                    zone.register(sit.id);
                    if sit.clicked() {
                        commands.push(CouchCommand::RequestSeat { seat: Some(port) });
                    }
                }
            });
        });
}

fn draw_room_chat_stage(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    chat: &[ChatLine<'_>],
    chat_input: &mut String,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    ui.label(
        RichText::new("Room Chat")
            .font(ui_semibold(15.0))
            .color(TEXT),
    );
    ui.add_space(6.0);
    if chat.is_empty() {
        ui.label(
            RichText::new("No messages yet.")
                .font(ui_regular(13.0))
                .color(TEXT_MUTED),
        );
    } else {
        chat_lines(ui, "fn64-lobby-chat", chat, LOBBY_CHAT_HEIGHT);
    }
    ui.add_space(10.0);
    let field = chat_composer(ui, !room.muted_by_host(), chat_input, commands);
    zone.register_text_edit(field.id, field.enabled());
}

#[allow(clippy::too_many_arguments)]
fn draw_match_setup_column(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    seated_count: usize,
    spectators: &[&RoomMember<'_>],
    glyph_set: InputGlyphSet,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Match Setup")
                .font(ui_semibold(15.0))
                .color(TEXT),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            egui::Frame::new()
                .fill(RAISED)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(8, 2))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("{seated_count} / 4 seated"))
                            .font(mono_medium(11.0))
                            .color(TEXT_SECONDARY),
                    );
                });
        });
    });

    ui.add_space(8.0);

    // Spectators (members with seat == None).
    if !spectators.is_empty() {
        ui.label(
            RichText::new("Watching")
                .font(ui_medium(12.5))
                .color(TEXT_MUTED),
        );
        for member in spectators {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new(member.name)
                        .font(ui_semibold(13.0))
                        .color(TEXT),
                );
                let role = match (member.me, member.host) {
                    (true, true) => Some("You · Host"),
                    (true, false) => Some("You"),
                    (false, true) => Some("Host"),
                    (false, false) => None,
                };
                if let Some(role) = role {
                    ui.label(
                        RichText::new(role)
                            .font(ui_regular(11.5))
                            .color(TEXT_MUTED),
                    );
                }
                if room.game.is_some() {
                    let (text, color) = match member.game {
                        MemberGame::Checking => ("Checking…", TEXT_MUTED),
                        MemberGame::Ready => ("Has game", READY),
                        MemberGame::DifferentVersion => ("Different version", ALERT),
                        MemberGame::Missing => ("Missing game", ALERT),
                    };
                    ui.label(RichText::new(text).font(ui_regular(11.5)).color(color));
                }
                if let Some(ping) = member.ping_ms {
                    ui.label(
                        RichText::new(format!("{ping} ms"))
                            .font(mono_medium(11.5))
                            .color(TEXT_MUTED),
                    );
                }
                if room.phase == RoomPhase::Lobby && room.is_host && !member.me {
                    for seat in 1..=4 {
                        let assign = ui.small_button(format!("→ P{seat}"));
                        zone.register(assign.id);
                        if assign.clicked() {
                            commands.push(CouchCommand::AssignSeat {
                                member: member.id,
                                seat: Some(seat),
                            });
                        }
                    }
                }
            });
            member_controls(ui, room, member, Some(zone), commands);
        }
        ui.add_space(10.0);
    }

    match_controls(ui, room, glyph_set, zone, commands);
}

fn match_controls(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    glyph_set: InputGlyphSet,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let waiting = |ui: &mut Ui, text: &str| {
        ui.label(
            RichText::new(text)
                .font(ui_regular(13.0))
                .color(TEXT_MUTED),
        );
    };
    match room.phase {
        RoomPhase::Lobby if room.is_host => {
            if let Some(reason) = room.start_block {
                ui.label(
                    RichText::new(reason)
                        .font(ui_regular(12.5))
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(6.0);
            }
            let can_start = room.start_block.is_none();
            let start = ui.add_enabled_ui(can_start, |ui| {
                ui.add_sized(
                    Vec2::new(ui.available_width(), 40.0),
                    egui::Button::new(
                        RichText::new("Start Match")
                            .font(ui_semibold(14.5))
                            .color(CANVAS),
                    )
                    .fill(FOCUS_RING)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(10)),
                )
            });
            zone.register_enabled(start.inner.id, can_start);
            if start.inner.clicked() {
                commands.push(CouchCommand::StartMatch);
            }
            if can_start {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    paint_glyph_cap(ui, glyph_set, UiAction::Select);
                    ui.label(
                        RichText::new("Launch match for all seated players")
                            .font(ui_regular(11.5))
                            .color(TEXT_MUTED),
                    );
                });
            }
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
        if shown {
            ui.add_space(8.0);
            let btn = primary_button(ui, label);
            zone.register(btn.id);
            if btn.clicked() {
                commands.push(CouchCommand::EndMatch);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shareable_room_link_uses_fragment_keys_and_never_emits_query_keys() {
        assert_eq!(
            format_shareable_room_link("k7m4p2", None, None),
            "https://fn64.app/join/K7M4P2"
        );
        assert_eq!(
            format_shareable_room_link("K7M4P2", Some("9f2a"), Some(PRODUCTION_RELAY_URL)),
            "https://fn64.app/join/K7M4P2#key=9f2a"
        );
        assert_eq!(
            format_shareable_room_link("K7M4P2", Some("9f2a"), Some("wss://relay.fn64.app:443/")),
            "https://fn64.app/join/K7M4P2#key=9f2a"
        );
        let custom = format_shareable_room_link(
            "K7M4P2",
            Some("9f2a"),
            Some("wss://relay.example.com"),
        );
        assert_eq!(
            custom,
            "fn64://join/K7M4P2#key=9f2a&relay=wss%3A%2F%2Frelay.example.com"
        );
        assert!(!custom.contains("?key="));
    }
}

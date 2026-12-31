//! Obsidian Cinema Pre-Game Room Staging, Room Chat, Voice Controls, and
//! In-Game Click-Through Playing HUD (`#1380`).
//!
//! Uses only native `egui 0.36` solid/alpha fills and `1px`-`2px` solid strokes
//! (zero backdrop blur, zero drop-shadow blur, zero dashed-stroke hacks).

use std::time::{SystemTime, UNIX_EPOCH};

use egui::{
    Align2, Color32, CornerRadius, Id, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use super::cover::{paint_game_cover_rounded, CoverTextureCache};
use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::icons::{paint_icon, Icon};
use super::model::{
    ChatLine, CouchCommand, GameSnapshot, InputGlyphSet, LinkQuality, MemberGame, RoomInfo,
    RoomMember, RoomNotice, RoomPhase, VoiceModeChoice, VoiceState,
};
use super::theme::{
    display_font, mono_medium, mono_semibold, ui_medium, ui_regular, ui_semibold, ALERT, AMBER,
    BUILDING, CANVAS, CTA_BG, CTA_FG, EMERALD, HAIRLINE, HAIRLINE_STRONG, HOME_FOCUS_RING,
    RAIL_CARD_BG, RAIL_CARD_HOVER, READY, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{
    form_compact_button, form_select_row_state, paint_focus_ring, primary_button, secondary_button,
    status_dot,
};

pub(super) const QUICK_CHAT_PHRASES: [&str; 4] = ["Ready!", "One sec", "Good game", "Rematch?"];

const CHAT_CHAR_LIMIT: usize = 280;
const GOOD_PING_MS: u32 = 90;
const FAIR_PING_MS: u32 = 180;
/// Bottom-left in-game chat toast lifetime: full alpha for 6s, fade over last 2s.
const TOAST_FULL_SECS: f32 = 6.0;
const TOAST_TOTAL_SECS: f32 = 8.0;
const TOAST_MAX_LINES: usize = 3;

/// Persistent UI state for pre-game room staging (seat selection, Peer Options
/// tray, and Couch TV Quick Chat selection).
#[derive(Debug, Clone)]
pub(super) struct RoomStagingState {
    /// Focused controller port (`1..=4`) for Couch TV `X Peer Options`.
    pub selected_seat: u8,
    /// Member id whose inline Peer Options tray is expanded (`None` = collapsed).
    pub peer_options_member: Option<u8>,
    /// Highlighted phrase index (`0..4`) in Couch TV Quick Chat (`RB` sends).
    pub quick_chat_index: usize,
    /// True when the host clicked `Change Game` to jump back to Library selection.
    pub request_library_tab: bool,
}

impl Default for RoomStagingState {
    fn default() -> Self {
        Self {
            selected_seat: 2,
            peer_options_member: None,
            quick_chat_index: 0,
            request_library_tab: false,
        }
    }
}

impl RoomStagingState {
    /// Toggle Peer Options for the currently selected remote seated member.
    pub(super) fn toggle_selected_peer_options(&mut self, room: &RoomInfo<'_>) -> bool {
        let target = room
            .members
            .iter()
            .find(|m| !m.me && m.seat == Some(self.selected_seat))
            .or_else(|| room.members.iter().find(|m| !m.me && m.seat.is_some()));
        let Some(member) = target else {
            self.peer_options_member = None;
            return false;
        };
        self.selected_seat = member.seat.unwrap_or(self.selected_seat);
        if self.peer_options_member == Some(member.id) {
            self.peer_options_member = None;
        } else {
            self.peer_options_member = Some(member.id);
        }
        true
    }

    pub(super) fn selected_quick_phrase(&self) -> &'static str {
        QUICK_CHAT_PHRASES[self.quick_chat_index % QUICK_CHAT_PHRASES.len()]
    }

    pub(super) fn cycle_quick_phrase(&mut self) {
        self.quick_chat_index = (self.quick_chat_index + 1) % QUICK_CHAT_PHRASES.len();
    }
}

/// Output returned by [`draw_lobby`].
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct LobbyFrameOutcome {
    pub ptt_held: bool,
    pub switch_to_library: bool,
}

pub(super) fn pad_talk_id() -> Id {
    Id::new("fn64-pad-talk-target")
}

pub(super) fn talk_held(button: &egui::Response) -> bool {
    let focused = button.has_focus() && button.enabled();
    let pad = button.ctx.data_mut(|data| {
        let target = data.get_temp::<Option<Id>>(pad_talk_id()).flatten();
        if target != Some(button.id) {
            return false;
        }
        if !focused {
            data.remove::<Option<Id>>(pad_talk_id());
        }
        focused
    });
    pad || (button.is_pointer_button_down_on() && button.enabled())
}

/// Color-coded accent triple `(fill, stroke, text)` for controller ports `P1`-`P4`.
pub(super) fn port_accent_colors(port: u8) -> (Color32, Color32, Color32) {
    match port {
        1 => (
            Color32::from_rgba_unmultiplied(64, 122, 232, 34),
            Color32::from_rgba_unmultiplied(88, 148, 255, 96),
            Color32::from_rgb(0x7F, 0xAF, 0xFF),
        ),
        2 => (
            Color32::from_rgba_unmultiplied(52, 199, 123, 34),
            Color32::from_rgba_unmultiplied(52, 199, 123, 98),
            Color32::from_rgb(0x6C, 0xE3, 0xA3),
        ),
        3 => (
            Color32::from_rgba_unmultiplied(229, 169, 60, 34),
            Color32::from_rgba_unmultiplied(229, 169, 60, 98),
            Color32::from_rgb(0xF2, 0xC6, 0x72),
        ),
        _ => (
            Color32::from_rgba_unmultiplied(166, 123, 245, 34),
            Color32::from_rgba_unmultiplied(166, 123, 245, 98),
            Color32::from_rgb(0xC6, 0xA8, 0xFA),
        ),
    }
}

/// Paint a compact color-coded `P1`-`P4` tag used in chat lines, toasts, and speaker pills.
pub(super) fn paint_port_tag(ui: &mut Ui, port: u8, compact: bool) {
    let (fill, stroke, text_color) = port_accent_colors(port);
    let size = if compact {
        Vec2::new(22.0, 16.0)
    } else {
        Vec2::new(24.0, 18.0)
    };
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        format!("P{port}"),
        mono_semibold(if compact { 9.5 } else { 10.5 }),
        text_color,
    );
}

/// Paint a 3-bar emerald vector equalizer indicator for an active speaker.
pub(super) fn paint_speaking_bars(ui: &mut Ui, level_pct: u8) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(12.0, 12.0), Sense::hover());
    let scale = (f32::from(level_pct.max(35).min(100)) / 100.0).clamp(0.4, 1.0);
    let heights = [
        rect.height() * (0.45 * scale).max(0.30),
        rect.height() * (0.95 * scale).max(0.55),
        rect.height() * (0.65 * scale).max(0.40),
    ];
    let bar_w = 2.5;
    let gap = 1.8;
    let total_w = bar_w * 3.0 + gap * 2.0;
    let start_x = rect.center().x - total_w * 0.5;
    let bottom = rect.bottom() - 1.0;
    for (i, h) in heights.into_iter().enumerate() {
        let x = start_x + i as f32 * (bar_w + gap);
        let bar = Rect::from_min_max(Pos2::new(x, bottom - h), Pos2::new(x + bar_w, bottom));
        ui.painter()
            .rect_filled(bar, CornerRadius::same(1), READY);
    }
}

/// Paint a discrete solid-rect RMS level meter (`segments` bars driven by `level_pct`).
pub(super) fn paint_rms_meter(ui: &mut Ui, level_pct: u8, segments: usize, active: bool) {
    let seg_w = 4.0;
    let seg_h = 10.0;
    let gap = 2.5;
    let total_w = segments as f32 * seg_w + (segments.saturating_sub(1) as f32) * gap;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, seg_h), Sense::hover());
    let lit = if active {
        ((usize::from(level_pct.min(100)) * segments + 50) / 100).min(segments)
    } else {
        0
    };
    let dim = Color32::from_rgb(0x23, 0x28, 0x36);
    for i in 0..segments {
        let x = rect.left() + i as f32 * (seg_w + gap);
        let bar = Rect::from_min_size(Pos2::new(x, rect.top()), Vec2::new(seg_w, seg_h));
        let fill = if i < lit {
            if i + 2 >= segments {
                ALERT
            } else if i + 4 >= segments {
                BUILDING
            } else {
                READY
            }
        } else {
            dim
        };
        ui.painter().rect_filled(bar, CornerRadius::same(1), fill);
    }
}

/// Format UTC `HH:MM` from Unix seconds (returns `None` for `0`).
pub(super) fn format_hh_mm(unix_secs: u64) -> Option<String> {
    if unix_secs == 0 {
        return None;
    }
    let day_secs = unix_secs % 86_400;
    let hours = day_secs / 3_600;
    let mins = (day_secs % 3_600) / 60;
    Some(format!("{hours:02}:{mins:02}"))
}

fn estimated_delay_frames(ping_ms: u32) -> (u8, u32) {
    let field_ms = 1000.0 / 60.0;
    let frames = (((f64::from(ping_ms) / 2.0 + 8.0) / field_ms).ceil() + 1.0).clamp(2.0, 15.0) as u8;
    let ms = (f64::from(frames) * field_ms).round() as u32;
    (frames, ms)
}

fn paint_dot_sep_inline(
    painter: &egui::Painter,
    anchor: Pos2,
    align: Align2,
    parts: &[String],
    font: egui::FontId,
    color: Color32,
) {
    if parts.is_empty() {
        return;
    }
    let galleys: Vec<_> = parts
        .iter()
        .map(|p| painter.layout_no_wrap(p.clone(), font.clone(), color))
        .collect();
    let gap = 11.0;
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
}

pub(super) fn link_indicator(ui: &mut Ui, link: LinkQuality) {
    let dot_color = match link.ping_ms {
        ..=GOOD_PING_MS => READY,
        91..=FAIR_PING_MS => BUILDING,
        _ => ALERT,
    };
    let text = format!("Delay {} ms / Ping {} ms", link.delay_ms, link.ping_ms);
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
        .inner_margin(egui::Margin::same(10))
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
                    .font(ui_regular(12.0))
                    .color(TEXT_SECONDARY),
            );
        });
}

pub(super) fn chat_lines(ui: &mut Ui, id: &str, chat: &[ChatLine<'_>], height: f32) {
    chat_lines_styled(ui, id, chat, height, false);
}

fn chat_lines_styled(ui: &mut Ui, id: &str, chat: &[ChatLine<'_>], height: f32, compact: bool) {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .max_height(height)
        .stick_to_bottom(true)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = if compact { 6.0 } else { 8.0 };
            for line in chat {
                if line.author.is_empty() {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(0x16, 0x1A, 0x24))
                        .stroke(Stroke::new(1.0, HAIRLINE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(10, 5))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(line.text)
                                    .font(ui_regular(if compact { 11.0 } else { 11.5 }))
                                    .color(TEXT_MUTED),
                            );
                        });
                } else if compact {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if let Some(port) = line.seat {
                            paint_port_tag(ui, port, true);
                        }
                        ui.label(
                            RichText::new(line.author)
                                .font(ui_semibold(12.0))
                                .color(TEXT),
                        );
                        ui.label(
                            RichText::new(line.text)
                                .font(ui_regular(12.0))
                                .color(TEXT_SECONDARY),
                        );
                    });
                } else {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            if let Some(port) = line.seat {
                                paint_port_tag(ui, port, false);
                            }
                            ui.label(
                                RichText::new(line.author)
                                    .font(ui_semibold(12.5))
                                    .color(TEXT),
                            );
                            if let Some(ts) = format_hh_mm(line.received_at_unix_secs) {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(ts)
                                                .font(mono_medium(10.5))
                                                .color(TEXT_MUTED),
                                        );
                                    },
                                );
                            }
                        });
                        ui.label(
                            RichText::new(line.text)
                                .font(ui_regular(12.5))
                                .color(TEXT_SECONDARY),
                        );
                    });
                }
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
    field
}

pub(super) fn draw_cheats(ui: &mut Ui, room: &RoomInfo<'_>) {
    let labels = room.cheat_labels;
    let (text, color) = if labels.is_empty() {
        ("Cheats: Off (host disallowed)".to_owned(), TEXT_SECONDARY)
    } else {
        (
            format!(
                "Host Cheats Active ({}): {}",
                labels.len(),
                labels.join(", ")
            ),
            AMBER,
        )
    };
    ui.add(egui::Label::new(RichText::new(text).strong().color(color)).wrap());
    let scope = if !room.is_host {
        "Controlled by host"
    } else if labels.is_empty() {
        "Off for all players"
    } else {
        "Active for all players"
    };
    ui.label(RichText::new(scope).small().color(TEXT_MUTED));
}

pub(super) fn paint_speaking_dot(ui: &mut Ui, speaking: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    let color = if speaking { EMERALD } else { HAIRLINE };
    ui.painter().circle_filled(rect.center(), 4.0, color);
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

/// Clean 3-state voice mode strip (`Muted | Push-to-Talk [V] | Open Mic`) paired
/// with a single `Deafen` toggle (zero redundant `Mute Self` button).
pub(super) fn voice_controls(
    ui: &mut Ui,
    room: Option<&RoomInfo<'_>>,
    muted: bool,
    deafened: bool,
    mut zone: Option<&mut FocusZone>,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let voice = room.and_then(|room| room.voice);
    let current_mode = match voice {
        Some(v) if v.muted => VoiceModeChoice::Muted,
        Some(v) => v.mode,
        None if muted => VoiceModeChoice::Muted,
        None => VoiceModeChoice::PushToTalk,
    };
    let host_muted = room.is_some_and(|r| r.muted_by_host());
    let mut ptt_held = false;

    ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);
    ui.spacing_mut().item_spacing.x = 6.0;

    let modes = [
        (VoiceModeChoice::Muted, "Muted"),
        (VoiceModeChoice::PushToTalk, "PTT"),
        (VoiceModeChoice::OpenMic, "Open Mic"),
    ];
    for (mode, label) in modes {
        let active = current_mode == mode;
        let is_ptt = mode == VoiceModeChoice::PushToTalk;
        let enabled = if is_ptt {
            !host_muted && current_mode != VoiceModeChoice::OpenMic && !muted && !deafened
                || current_mode != VoiceModeChoice::PushToTalk && !host_muted
        } else {
            !host_muted || mode == VoiceModeChoice::Muted
        };
        let mut button = voice_button(label, active);
        if is_ptt {
            button = button.sense(Sense::click_and_drag());
        }
        let btn = room_button(ui, &mut zone, enabled, button);
        if is_ptt && active && !host_muted && !muted && !deafened {
            ptt_held = talk_held(&btn);
        }
        if btn.clicked() && !active {
            match mode {
                VoiceModeChoice::Muted => {
                    commands.push(CouchCommand::SetVoiceMode(VoiceModeChoice::Muted));
                    if !muted {
                        commands.push(CouchCommand::SetMuted(true));
                    }
                }
                VoiceModeChoice::PushToTalk => {
                    if muted {
                        commands.push(CouchCommand::SetMuted(false));
                    }
                    commands.push(CouchCommand::SetVoiceMode(VoiceModeChoice::PushToTalk));
                }
                VoiceModeChoice::OpenMic => {
                    if muted {
                        commands.push(CouchCommand::SetMuted(false));
                    }
                    commands.push(CouchCommand::SetVoiceMode(VoiceModeChoice::OpenMic));
                }
            }
        }
    }

    let deafen = room_button(ui, &mut zone, true, voice_button("Deafen", deafened));
    if deafen.clicked() {
        commands.push(CouchCommand::SetDeafened(!deafened));
    }
    ptt_held
}

/// Compact 3-state + Deafen voice card embedded directly in the Paused `Esc`
/// Command Rail root menu (`ingame-paused-1280x760.png`).
pub(super) fn draw_rail_voice_strip(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    compact: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let Some(room) = &snapshot.room else {
        return false;
    };
    let voice = room.voice;
    let muted = voice.map_or(snapshot.muted, |v| v.muted);
    let deafened = voice.map_or(snapshot.deafened, |v| v.deafened);
    let mode = match voice {
        Some(v) if v.muted => VoiceModeChoice::Muted,
        Some(v) => v.mode,
        None if muted => VoiceModeChoice::Muted,
        None => VoiceModeChoice::PushToTalk,
    };
    let host_muted = room.muted_by_host();
    let mode_label = match mode {
        VoiceModeChoice::Muted => "Muted",
        VoiceModeChoice::PushToTalk => "Push-to-Talk",
        VoiceModeChoice::OpenMic => "Open Mic",
    };
    let ptt_key = snapshot
        .controls
        .map(|c| c.ptt_key_label)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("off"));

    let mut ptt_held = false;
    egui::Frame::new()
        .fill(RAIL_CARD_BG)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(10, if compact { 5 } else { 9 }))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let parts = ["Voice".to_owned(), mode_label.to_owned()];
                let right_reserve = if ptt_key.is_some() { 34.0 } else { 0.0 };
                let (trect, _) = ui.allocate_exact_size(
                    Vec2::new((ui.available_width() - right_reserve).max(80.0), 16.0),
                    Sense::hover(),
                );
                paint_dot_sep_inline(
                    ui.painter(),
                    Pos2::new(trect.left(), trect.center().y),
                    Align2::LEFT_CENTER,
                    &parts,
                    ui_medium(11.0),
                    TEXT_MUTED,
                );
                if let Some(ptt_key) = ptt_key {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let cap_w = (ptt_key.len() as f32 * 6.5 + 10.0).max(20.0);
                        let (cap_rect, _) =
                            ui.allocate_exact_size(Vec2::new(cap_w, 18.0), Sense::hover());
                        ui.painter().rect(
                            cap_rect,
                            CornerRadius::same(4),
                            SURFACE_ELEVATED,
                            Stroke::new(1.0, HAIRLINE_STRONG),
                            StrokeKind::Inside,
                        );
                        ui.painter().text(
                            cap_rect.center(),
                            Align2::CENTER_CENTER,
                            ptt_key,
                            mono_medium(10.0),
                            TEXT_SECONDARY,
                        );
                    });
                }
            });
            ui.add_space(if compact { 4.0 } else { 7.0 });
            let avail = ui.available_width();
            let gap = 5.0;
            let btn_w = ((avail - gap * 3.0) / 4.0).floor().max(48.0);
            let btn_h = 32.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                let items = [
                    ("Muted", mode == VoiceModeChoice::Muted, 0u8),
                    ("PTT", mode == VoiceModeChoice::PushToTalk, 1u8),
                    ("Open", mode == VoiceModeChoice::OpenMic, 2u8),
                    ("Deafen", deafened, 3u8),
                ];
                for (label, active, kind) in items {
                    let enabled = match kind {
                        0 | 3 => true,
                        _ => !host_muted,
                    };
                    let fill = if active {
                        CTA_BG
                    } else {
                        Color32::from_rgb(0x1B, 0x20, 0x2C)
                    };
                    let fg = if active { CTA_FG } else { TEXT_SECONDARY };
                    let resp = ui.add_enabled(
                        enabled,
                        egui::Button::new(RichText::new(label).font(ui_semibold(11.0)).color(fg))
                            .fill(fill)
                            .stroke(if active {
                                Stroke::NONE
                            } else {
                                Stroke::new(1.0, HAIRLINE)
                            })
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(btn_w, btn_h)),
                    );
                    paint_focus_ring(ui, &resp);
                    zone.register_enabled(resp.id, resp.enabled());
                    if resp.clicked() {
                        match kind {
                            0 => {
                                commands.push(CouchCommand::SetVoiceMode(VoiceModeChoice::Muted));
                                if !muted {
                                    commands.push(CouchCommand::SetMuted(true));
                                }
                            }
                            1 => {
                                if muted {
                                    commands.push(CouchCommand::SetMuted(false));
                                }
                                commands
                                    .push(CouchCommand::SetVoiceMode(VoiceModeChoice::PushToTalk));
                            }
                            2 => {
                                if muted {
                                    commands.push(CouchCommand::SetMuted(false));
                                }
                                commands.push(CouchCommand::SetVoiceMode(VoiceModeChoice::OpenMic));
                            }
                            _ => {
                                commands.push(CouchCommand::SetDeafened(!deafened));
                            }
                        }
                    }
                    if kind == 1 && active && !host_muted && !deafened {
                        ptt_held = talk_held(&resp);
                    }
                }
            });
            if host_muted {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Chat and voice muted by host")
                        .font(ui_regular(11.0))
                        .color(ALERT),
                );
            }
        });
    ptt_held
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
                voice_button(label, peer.muted).min_size(Vec2::new(88.0, 24.0)),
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
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        let label = if member.chat_muted {
            "Unmute Room"
        } else {
            "Mute Room"
        };
        let mute = form_compact_button(ui, label, 26.0, false)
            .on_hover_text("Control this member's chat and voice for everyone in the room");
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(mute.id, mute.rect);
        }
        if mute.clicked() {
            commands.push(CouchCommand::SetPeerChatMuted {
                member: member.id,
                muted: !member.chat_muted,
            });
        }
        let kick = form_compact_button(ui, "Kick", 26.0, true);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(kick.id, kick.rect);
        }
        if kick.clicked() {
            commands.push(CouchCommand::KickPeer { member: member.id });
        }
        let confirm_id = ui.make_persistent_id(("ban", room.code, member.id, member.name));
        let now = ui.input(|input| input.time);
        let armed = ui.data(|d| {
            d.get_temp::<f64>(confirm_id)
                .is_some_and(|until| now < until)
        });
        let ban = form_compact_button(ui, if armed { "Confirm Ban" } else { "Ban" }, 26.0, true);
        if let Some(z) = zone {
            z.register_with_rect(ban.id, ban.rect);
        }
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

/// Obsidian Cinema Pre-Game Room Staging (`staging-desktop-1280x760.png` and
/// `staging-couch-720p.png`):
/// - Clean single-row header with box art, title, ONE `E2EE` lock pill, room
///   code, and 1-click Copy Invite Link.
/// - Left column: stacked `P1`-`P4` seat cards with explicit Room Protocol v5
///   `Ready` toggle, emerald active-speaker border, neutral RTT pills, per-peer
///   options tray, single `Host Cheats` control, and prominent `Start Match`.
/// - Right column: `Room Chat` with color-coded `P1`-`P4` tags & `HH:MM`
///   timestamps, curated Quick-Chat phrases, and unified `Muted | Push-to-Talk
///   [V] | Open Mic` + `Deafen` + 12-segment RMS level meter (or pure-gamepad
///   `L3 Push-to-Talk` + `RB Quick Chat` in Couch TV `1.5x`).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_lobby(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    chat: &[ChatLine<'_>],
    chat_input: &mut String,
    staging: &mut RoomStagingState,
    cover_cache: &mut CoverTextureCache,
    glyph_set: InputGlyphSet,
    ptt_key_label: Option<&str>,
    focus: &mut FocusGraph,
    commands: &mut Vec<CouchCommand>,
) -> LobbyFrameOutcome {
    let mut outcome = LobbyFrameOutcome::default();
    let mut zone = FocusZone::new(FocusZoneId::HOME_ROOM);

    if let Some(binding) = room.review_policy {
        draw_policy_review_gate(ui, room, binding, &mut zone, commands);
        focus.register_zone(zone);
        return outcome;
    }

    // Clear stale peer options tray if that peer left.
    if let Some(id) = staging.peer_options_member {
        if !room.members.iter().any(|m| m.id == id && !m.me) {
            staging.peer_options_member = None;
        }
    }

    let avail_w = ui.available_width();
    let narrow = avail_w < 820.0;
    let stack_cols = avail_w < 644.0;
    let gamepad = glyph_set.is_gamepad();

    if let Some(notice) = room.notice {
        notice_card(ui, notice);
        ui.add_space(if narrow { 6.0 } else { 10.0 });
    }

    // 1. Staging Header: Cover + Title + ONE E2EE lock pill | Code + Copy Link + Leave.
    draw_staging_header(
        ui,
        room,
        cover_cache,
        narrow,
        gamepad,
        &mut zone,
        commands,
    );
    ui.add_space(if narrow { 8.0 } else { 16.0 });

    // 2. Main 2-column split (Left ~56% Ports + Start Match, Right ~44% Chat + Voice),
    // stacking vertically below 644 pt so narrow viewports never clip horizontally.
    let split_gap = if narrow { 14.0 } else { 20.0 };
    let (left_w, right_w) = if stack_cols {
        (avail_w, avail_w)
    } else {
        let right = if narrow {
            ((avail_w - split_gap) * 0.44).floor().clamp(300.0, 420.0)
        } else {
            ((avail_w - split_gap) * 0.42).floor().clamp(390.0, 520.0)
        };
        let left = (avail_w - right - split_gap).max(300.0);
        (left, right)
    };

    let seated_count = room.members.iter().filter(|m| m.seat.is_some()).count();
    let ready_count = room
        .members
        .iter()
        .filter(|m| m.seat.is_some() && m.ready)
        .count();
    let max_peer_ping = room
        .link
        .map(|l| l.ping_ms)
        .or_else(|| room.members.iter().filter_map(|m| m.ping_ms).max());

    let mut draw_left_column = |ui: &mut Ui,
                                staging: &mut RoomStagingState,
                                zone: &mut FocusZone,
                                commands: &mut Vec<CouchCommand>| {
        ui.set_width(left_w);
        ui.spacing_mut().item_spacing.y = 0.0;

        if !narrow {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Controller Ports")
                        .font(ui_semibold(13.0))
                        .color(TEXT_SECONDARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let delay_text = if let Some(link) = room.link {
                        let frames = ((f64::from(link.delay_ms) * 60.0 / 1000.0).round() as u8)
                            .max(1);
                        format!("Input delay {frames} frames ({} ms)", link.delay_ms)
                    } else if let Some(ping) = max_peer_ping {
                        let (frames, ms) = estimated_delay_frames(ping);
                        format!("Est. input delay {frames} frames ({ms} ms)")
                    } else {
                        format!("{ready_count}/{seated_count} ready")
                    };
                    ui.label(
                        RichText::new(delay_text)
                            .font(mono_medium(11.5))
                            .color(TEXT_MUTED),
                    );
                });
            });
            ui.add_space(10.0);
        }

        let card_gap = if narrow { 7.0 } else { 10.0 };
        for port in 1u8..=4 {
            match room.members.iter().find(|m| m.seat == Some(port)) {
                Some(member) => draw_staged_seat_card(
                    ui,
                    left_w,
                    port,
                    room,
                    member,
                    staging,
                    narrow,
                    gamepad,
                    zone,
                    commands,
                ),
                None => draw_staged_open_seat_card(
                    ui,
                    left_w,
                    port,
                    seated_count,
                    room,
                    narrow,
                    gamepad,
                    zone,
                    commands,
                ),
            }
            if port < 4 {
                ui.add_space(card_gap);
            }
        }

        // Compact spectators list when any unseated watchers are present.
        let spectators: Vec<&RoomMember<'_>> =
            room.members.iter().filter(|m| m.seat.is_none()).collect();
        if !spectators.is_empty() {
            ui.add_space(8.0);
            draw_spectators_strip(ui, room, &spectators, zone, commands);
        }

        ui.add_space(if narrow { 8.0 } else { 18.0 });
        draw_staging_left_footer(
            ui,
            left_w,
            room,
            seated_count,
            ready_count,
            narrow,
            gamepad,
            zone,
            commands,
            &mut outcome.switch_to_library,
        );
    };

    if stack_cols {
        ui.vertical(|ui| {
            draw_left_column(ui, staging, &mut zone, commands);
            ui.add_space(split_gap);
            ui.vertical(|ui| {
                ui.set_width(right_w);
                outcome.ptt_held = draw_staging_chat_and_voice_card(
                    ui,
                    right_w,
                    room,
                    chat,
                    chat_input,
                    staging,
                    narrow,
                    gamepad,
                    ptt_key_label,
                    &mut zone,
                    commands,
                );
            });
        });
    } else {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = split_gap;
            ui.vertical(|ui| {
                draw_left_column(ui, staging, &mut zone, commands);
            });
            ui.vertical(|ui| {
                ui.set_width(right_w);
                outcome.ptt_held = draw_staging_chat_and_voice_card(
                    ui,
                    right_w,
                    room,
                    chat,
                    chat_input,
                    staging,
                    narrow,
                    gamepad,
                    ptt_key_label,
                    &mut zone,
                    commands,
                );
            });
        });
    }

    if gamepad {
        ui.add_space(8.0);
        draw_couch_staging_footer_hints(ui, room, glyph_set, ptt_key_label);
    }

    if staging.request_library_tab {
        staging.request_library_tab = false;
        outcome.switch_to_library = true;
    }

    focus.register_zone(zone);
    outcome
}

fn draw_policy_review_gate(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    binding: [u8; 32],
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    egui::Frame::new()
        .fill(RAIL_CARD_BG)
        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::same(22))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().min(560.0));
            ui.label(
                RichText::new("Review room before playing")
                    .font(display_font(22.0))
                    .color(TEXT),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(room.game.unwrap_or("Waiting for the host to choose a game"))
                    .font(ui_medium(14.0))
                    .color(TEXT_SECONDARY),
            );
            ui.add_space(12.0);
            draw_cheats(ui, room);
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if let Some(error) = room.policy_error {
                    ui.label(RichText::new(error).color(ALERT));
                } else {
                    let label = if room.members.iter().any(|m| m.me) {
                        "Accept Host Cheats"
                    } else if room.cheat_labels.is_empty() {
                        "Join Room"
                    } else {
                        "Join with Host Cheats"
                    };
                    let accept = primary_button(ui, label);
                    zone.register(accept.id);
                    if accept.clicked() {
                        commands.push(CouchCommand::ConfirmRoomPolicy(binding));
                    }
                }
                let cancel = secondary_button(ui, "Cancel");
                zone.register(cancel.id);
                if cancel.clicked() {
                    commands.push(CouchCommand::LeaveRoom);
                }
            });
        });
}

#[allow(clippy::too_many_arguments)]
fn draw_staging_header(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    cover_cache: &mut CoverTextureCache,
    narrow: bool,
    gamepad: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let header_h = if narrow { 36.0 } else { 44.0 };
    let stack_header = ui.available_width() < 600.0;
    let mut draw_right_cluster = |ui: &mut Ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if !gamepad {
            let leave = ui.add(
                egui::Button::new(
                    RichText::new("Leave")
                        .font(ui_medium(12.5))
                        .color(TEXT_SECONDARY),
                )
                .fill(RAIL_CARD_BG)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(66.0, 34.0)),
            );
            paint_focus_ring(ui, &leave);
            zone.register(leave.id);
            if leave.clicked() {
                commands.push(CouchCommand::LeaveRoom);
            }
        }

        let copy_label = if gamepad {
            "Y  Copy Link"
        } else {
            "Copy Invite Link"
        };
        let copy_btn = ui
            .add(
                egui::Button::new(
                    RichText::new(copy_label)
                        .font(ui_medium(if narrow { 11.5 } else { 12.5 }))
                        .color(TEXT),
                )
                .fill(Color32::from_rgb(0x18, 0x1D, 0x28))
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(
                    if narrow { 108.0 } else { 128.0 },
                    34.0,
                )),
            )
            .on_hover_text("Copy invite link to clipboard");
        paint_focus_ring(ui, &copy_btn);
        zone.register(copy_btn.id);
        if copy_btn.clicked() {
            commands.push(CouchCommand::CopyRoomLink);
        }

        // Room code pill (emitted right-to-left: code then "Code" label).
        egui::Frame::new()
            .fill(RAIL_CARD_BG)
            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(if narrow { 10 } else { 12 }, 7))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    ui.label(
                        RichText::new(room.code)
                            .font(mono_semibold(if narrow { 13.0 } else { 14.5 }))
                            .color(TEXT),
                    );
                    if !narrow {
                        ui.label(
                            RichText::new("Code")
                                .font(ui_regular(11.5))
                                .color(TEXT_MUTED),
                        );
                    }
                });
            });
    };

    ui.horizontal(|ui| {
        ui.set_min_height(header_h);
        ui.spacing_mut().item_spacing.x = if narrow { 10.0 } else { 14.0 };

        let game_title = room.game.unwrap_or("Room Lobby");
        let thumb_size = if narrow {
            Vec2::new(46.0, 32.0)
        } else {
            Vec2::new(58.0, 40.0)
        };
        let (thumb_rect, _) = ui.allocate_exact_size(thumb_size, Sense::hover());
        paint_game_cover_rounded(
            ui.ctx(),
            ui.painter(),
            thumb_rect,
            cover_cache,
            if room.game_cover_hash.is_empty() {
                game_title
            } else {
                room.game_cover_hash
            },
            room.game_custom_cover,
            if room.game_cover_hash.is_empty() {
                game_title
            } else {
                room.game_cover_hash
            },
            "",
            6,
            Stroke::new(1.0, HAIRLINE_STRONG),
        );

        let title_text = match room.game {
            Some(game) => game,
            None if room.is_host => "Pick a game from Library",
            None => "Host is picking a game...",
        };
        ui.add(
            egui::Label::new(
                RichText::new(title_text)
                    .font(display_font(if narrow { 18.0 } else { 22.0 }))
                    .color(if room.game.is_some() {
                        TEXT
                    } else {
                        TEXT_MUTED
                    }),
            )
            .truncate(),
        );

        // Single E2EE lock pill in the staging header (never duplicated in chat).
        egui::Frame::new()
            .fill(Color32::from_rgba_unmultiplied(52, 199, 123, 24))
            .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(52, 199, 123, 86)))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::symmetric(8, 3))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(11.0), Sense::hover());
                    paint_icon(ui.painter(), icon_rect, Icon::Lock, READY);
                    ui.label(
                        RichText::new("E2EE")
                            .font(mono_semibold(if narrow { 10.0 } else { 11.0 }))
                            .color(Color32::from_rgb(0x76, 0xE6, 0xAB)),
                    );
                });
            });

        if !stack_header {
            // Right cluster: Code pill + 1-click Copy Invite Link + Leave (non-gamepad).
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                draw_right_cluster(ui);
            });
        }
    });

    if stack_header {
        ui.add_space(6.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            draw_right_cluster(ui);
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_staged_seat_card(
    ui: &mut Ui,
    width: f32,
    port: u8,
    room: &RoomInfo<'_>,
    member: &RoomMember<'_>,
    staging: &mut RoomStagingState,
    narrow: bool,
    gamepad: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let voice_peer = room.voice.map(|v| v.peer(member.id));
    let speaking = room.voice.is_some_and(|v| {
        if member.me {
            v.local_speaking
        } else {
            v.peer(member.id).speaking
        }
    });
    let level_pct = room.voice.map_or(0, |v| {
        if member.me {
            v.local_level_pct
        } else {
            v.peer(member.id).level_pct
        }
    });
    let peer_muted = voice_peer.is_some_and(|p| p.muted);
    let peer_vol = voice_peer.map_or(100, |p| p.volume_pct);
    let is_selected = gamepad && staging.selected_seat == port;

    let fill = if speaking {
        Color32::from_rgba_unmultiplied(17, 36, 30, 245)
    } else {
        RAIL_CARD_BG
    };
    let stroke = if speaking {
        Stroke::new(1.5, READY)
    } else if is_selected {
        Stroke::new(2.0, HOME_FOCUS_RING)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };
    let pad_x = if narrow { 11 } else { 14 };
    let pad_y = if narrow { 8 } else { 12 };
    let card_h = if narrow { 54.0 } else { 68.0 };

    let card_resp = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(11))
        .inner_margin(egui::Margin::symmetric(pad_x, pad_y))
        .show(ui, |ui| {
            ui.set_width((width - f32::from(pad_x) * 2.0 - 2.0).max(0.0));
            ui.set_min_height((card_h - f32::from(pad_y) * 2.0).max(32.0));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = if narrow { 10.0 } else { 12.0 };

                // Color-coded P1-P4 port badge square.
                let (badge_fill, badge_stroke, badge_fg) = port_accent_colors(port);
                let badge_side = if narrow { 32.0 } else { 36.0 };
                let (badge_rect, _) =
                    ui.allocate_exact_size(Vec2::splat(badge_side), Sense::hover());
                ui.painter().rect(
                    badge_rect,
                    CornerRadius::same(8),
                    badge_fill,
                    Stroke::new(1.0, badge_stroke),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    badge_rect.center(),
                    Align2::CENTER_CENTER,
                    format!("P{port}"),
                    mono_semibold(if narrow { 12.0 } else { 13.0 }),
                    badge_fg,
                );

                // Middle: Name + role/speaking line + exception/status subtitle.
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        ui.label(
                            RichText::new(member.name)
                                .font(ui_semibold(if narrow { 13.5 } else { 14.5 }))
                                .color(TEXT),
                        );
                        let role_parts: Option<Vec<String>> = match (member.me, member.host) {
                            (true, true) => Some(vec!["Host".to_owned(), "You".to_owned()]),
                            (true, false) => Some(vec!["You".to_owned()]),
                            (false, true) => Some(vec!["Host".to_owned()]),
                            (false, false) => None,
                        };
                        if let Some(parts) = role_parts {
                            egui::Frame::new()
                                .fill(Color32::from_rgb(0x1D, 0x22, 0x30))
                                .stroke(Stroke::new(1.0, HAIRLINE))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(6, 1))
                                .show(ui, |ui| {
                                    let font = ui_medium(if narrow { 10.0 } else { 10.5 });
                                    let w: f32 = parts
                                        .iter()
                                        .map(|p| {
                                            ui.painter()
                                                .layout_no_wrap(p.clone(), font.clone(), TEXT_SECONDARY)
                                                .size()
                                                .x
                                        })
                                        .sum::<f32>()
                                        + 11.0 * (parts.len().saturating_sub(1) as f32);
                                    let (r, _) = ui.allocate_exact_size(
                                        Vec2::new(w.ceil(), 13.0),
                                        Sense::hover(),
                                    );
                                    paint_dot_sep_inline(
                                        ui.painter(),
                                        Pos2::new(r.left(), r.center().y),
                                        Align2::LEFT_CENTER,
                                        &parts,
                                        font,
                                        TEXT_SECONDARY,
                                    );
                                });
                        }
                        if speaking {
                            paint_speaking_bars(ui, level_pct);
                            if !narrow {
                                ui.label(
                                    RichText::new("Speaking")
                                        .font(ui_medium(11.5))
                                        .color(READY),
                                );
                            }
                        }
                    });

                    // Subtitle: exception-only (never redundant "ROM matched").
                    let rom_exception = if room.game.is_some() {
                        match member.game {
                            MemberGame::Ready => None,
                            MemberGame::Checking => Some(("Checking ROM...", TEXT_MUTED)),
                            MemberGame::DifferentVersion => Some(("Wrong version", BUILDING)),
                            MemberGame::Missing => Some(("Needs ROM", BUILDING)),
                        }
                    } else {
                        None
                    };
                    if let Some((text, color)) = rom_exception {
                        ui.label(
                            RichText::new(text)
                                .font(ui_medium(if narrow { 11.0 } else { 11.5 }))
                                .color(color),
                        );
                    } else if member.chat_muted {
                        ui.label(
                            RichText::new("Muted by host")
                                .font(ui_medium(if narrow { 11.0 } else { 11.5 }))
                                .color(ALERT),
                        );
                    } else if narrow && speaking {
                        let mut parts = vec!["Speaking".to_owned()];
                        if let Some(region) = member.region.filter(|s| !s.is_empty()) {
                            parts.push(region.to_owned());
                        }
                        let (r, _) = ui.allocate_exact_size(Vec2::new(150.0, 14.0), Sense::hover());
                        paint_dot_sep_inline(
                            ui.painter(),
                            Pos2::new(r.left(), r.center().y),
                            Align2::LEFT_CENTER,
                            &parts,
                            ui_medium(11.0),
                            READY,
                        );
                    } else if !member.me && peer_muted {
                        ui.label(
                            RichText::new("Mic muted")
                                .font(ui_regular(if narrow { 11.0 } else { 11.5 }))
                                .color(TEXT_MUTED),
                        );
                    } else if member.me {
                        ui.label(
                            RichText::new("Local controller")
                                .font(ui_regular(if narrow { 11.0 } else { 11.5 }))
                                .color(TEXT_MUTED),
                        );
                    } else if let Some(region) = member.region.filter(|s| !s.is_empty()) {
                        ui.label(
                            RichText::new(region)
                                .font(ui_regular(if narrow { 11.0 } else { 11.5 }))
                                .color(TEXT_MUTED),
                        );
                    }
                });

                // Right cluster: Ready toggle/pill + neutral RTT pill + Peer Options / volume.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = if narrow { 6.0 } else { 8.0 };

                    // Per-peer volume / Peer Options button on remote seats.
                    if !member.me {
                        let is_open = staging.peer_options_member == Some(member.id);
                        if gamepad {
                            if is_selected || is_open {
                                let btn = ui.add(
                                    egui::Button::new(
                                        RichText::new("X  Options")
                                            .font(ui_medium(11.0))
                                            .color(TEXT),
                                    )
                                    .fill(if is_open {
                                        RAIL_CARD_HOVER
                                    } else {
                                        Color32::from_rgb(0x1B, 0x20, 0x2C)
                                    })
                                    .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                                    .corner_radius(CornerRadius::same(7))
                                    .min_size(Vec2::new(72.0, 32.0)),
                                );
                                paint_focus_ring(ui, &btn);
                                zone.register(btn.id);
                                if btn.clicked() {
                                    staging.selected_seat = port;
                                    staging.peer_options_member =
                                        if is_open { None } else { Some(member.id) };
                                }
                            }
                        } else {
                            let vol_text = if peer_muted {
                                "Muted".to_owned()
                            } else {
                                format!("{peer_vol}%")
                            };
                            let (btn_rect, btn_resp) = ui.allocate_exact_size(
                                Vec2::new(66.0, 32.0),
                                Sense::CLICK | Sense::FOCUSABLE,
                            );
                            let bg = if is_open || btn_resp.hovered() {
                                RAIL_CARD_HOVER
                            } else {
                                Color32::from_rgb(0x18, 0x1D, 0x28)
                            };
                            ui.painter().rect(
                                btn_rect,
                                CornerRadius::same(7),
                                bg,
                                Stroke::new(1.0, if is_open { HAIRLINE_STRONG } else { HAIRLINE }),
                                StrokeKind::Inside,
                            );
                            let icon_rect = Rect::from_center_size(
                                Pos2::new(btn_rect.left() + 14.0, btn_rect.center().y),
                                Vec2::splat(12.0),
                            );
                            paint_icon(
                                ui.painter(),
                                icon_rect,
                                if peer_muted {
                                    Icon::VolumeMuted
                                } else {
                                    Icon::Volume
                                },
                                if peer_muted { TEXT_MUTED } else { TEXT_SECONDARY },
                            );
                            ui.painter().text(
                                Pos2::new(btn_rect.right() - 8.0, btn_rect.center().y),
                                Align2::RIGHT_CENTER,
                                vol_text,
                                mono_medium(11.0),
                                if peer_muted { TEXT_MUTED } else { TEXT_SECONDARY },
                            );
                            paint_focus_ring(ui, &btn_resp);
                            zone.register(btn_resp.id);
                            if btn_resp.clicked() {
                                staging.selected_seat = port;
                                staging.peer_options_member =
                                    if is_open { None } else { Some(member.id) };
                            }
                        }
                    }

                    // Neutral gray RTT pill for remote peers.
                    if let Some(ping) = member.ping_ms {
                        egui::Frame::new()
                            .fill(Color32::from_rgb(0x19, 0x1E, 0x29))
                            .stroke(Stroke::new(1.0, HAIRLINE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(7, 3))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(format!("{ping} ms"))
                                        .font(mono_medium(if narrow { 10.5 } else { 11.0 }))
                                        .color(TEXT_SECONDARY),
                                );
                            });
                    }

                    // Explicit Room Protocol v5 Ready toggle (self) / status pill (remote).
                    if room.phase == RoomPhase::Lobby {
                        let can_ready =
                            room.game.is_none() || member.game == MemberGame::Ready;
                        if member.me {
                            let fill = if member.ready {
                                Color32::from_rgba_unmultiplied(52, 199, 123, 32)
                            } else {
                                Color32::from_rgb(0x18, 0x1D, 0x28)
                            };
                            let stroke_col = if member.ready {
                                Color32::from_rgba_unmultiplied(52, 199, 123, 120)
                            } else {
                                HAIRLINE_STRONG
                            };
                            let fg = if member.ready {
                                Color32::from_rgb(0x76, 0xE6, 0xAB)
                            } else {
                                TEXT_SECONDARY
                            };
                            let label = if member.ready { "Ready" } else { "Ready Up" };
                            let resp = ui.add_enabled(
                                can_ready,
                                egui::Button::new(
                                    RichText::new(label)
                                        .font(ui_semibold(if narrow { 11.0 } else { 11.5 }))
                                        .color(fg),
                                )
                                .fill(fill)
                                .stroke(Stroke::new(1.0, stroke_col))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(if narrow { 72.0 } else { 80.0 }, 32.0)),
                            );
                            paint_focus_ring(ui, &resp);
                            zone.register_enabled(resp.id, resp.enabled());
                            if resp.clicked() {
                                commands.push(CouchCommand::SetReady(!member.ready));
                            }
                        } else if member.ready {
                            let pill_w = if narrow { 62.0 } else { 68.0 };
                            let pill_h = 26.0;
                            let (prect, _) =
                                ui.allocate_exact_size(Vec2::new(pill_w, pill_h), Sense::hover());
                            ui.painter().rect(
                                prect,
                                CornerRadius::same(7),
                                Color32::from_rgba_unmultiplied(52, 199, 123, 28),
                                Stroke::new(
                                    1.0,
                                    Color32::from_rgba_unmultiplied(52, 199, 123, 96),
                                ),
                                StrokeKind::Inside,
                            );
                            let icon_rect = Rect::from_center_size(
                                Pos2::new(prect.left() + 13.0, prect.center().y),
                                Vec2::splat(10.0),
                            );
                            paint_icon(ui.painter(), icon_rect, Icon::Check, READY);
                            ui.painter().text(
                                Pos2::new(prect.left() + 23.0, prect.center().y),
                                Align2::LEFT_CENTER,
                                "Ready",
                                ui_semibold(if narrow { 10.0 } else { 11.0 }),
                                Color32::from_rgb(0x76, 0xE6, 0xAB),
                            );
                        }
                    }
                });
            });
        })
        .response;

    if !member.me && card_resp.clicked() {
        staging.selected_seat = port;
    }

    // Inline Peer Options tray (Mute Peer, Volume, Host Moderation & Seat Reassign).
    if staging.peer_options_member == Some(member.id) && !member.me {
        ui.add_space(4.0);
        egui::Frame::new()
            .fill(Color32::from_rgb(0x10, 0x13, 0x1B))
            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width((width - 26.0).max(0.0));
                ui.spacing_mut().item_spacing.y = 6.0;
                member_controls(ui, room, member, Some(zone), commands);
                if room.phase == RoomPhase::Lobby && room.is_host {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.label(
                            RichText::new("Move:")
                                .font(ui_regular(11.5))
                                .color(TEXT_MUTED),
                        );
                        for target in (1u8..=4).filter(|&p| member.seat != Some(p)) {
                            let btn = form_compact_button(ui, &format!("P{target}"), 26.0, false);
                            zone.register_with_rect(btn.id, btn.rect);
                            if btn.clicked() {
                                commands.push(CouchCommand::AssignSeat {
                                    member: member.id,
                                    seat: Some(target),
                                });
                            }
                        }
                        let watch = form_compact_button(ui, "Watch", 26.0, false);
                        zone.register_with_rect(watch.id, watch.rect);
                        if watch.clicked() {
                            commands.push(CouchCommand::AssignSeat {
                                member: member.id,
                                seat: None,
                            });
                        }
                    });
                }
            });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_staged_open_seat_card(
    ui: &mut Ui,
    width: f32,
    port: u8,
    seated_count: usize,
    room: &RoomInfo<'_>,
    narrow: bool,
    gamepad: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let pad_x = if narrow { 11 } else { 14 };
    let pad_y = if narrow { 8 } else { 12 };
    let card_h = if narrow { 54.0 } else { 68.0 };
    let me_watching = room.members.iter().any(|m| m.me && m.seat.is_none());

    // Solid dim 1px border (rgba(255,255,255,0.055)) -- zero dashed strokes.
    egui::Frame::new()
        .fill(Color32::from_rgb(0x0E, 0x11, 0x18))
        .stroke(Stroke::new(
            1.0,
            Color32::from_rgba_unmultiplied(255, 255, 255, 14),
        ))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(egui::Margin::symmetric(pad_x, pad_y))
        .show(ui, |ui| {
            ui.set_width((width - f32::from(pad_x) * 2.0 - 2.0).max(0.0));
            ui.set_min_height((card_h - f32::from(pad_y) * 2.0).max(32.0));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = if narrow { 10.0 } else { 12.0 };
                let badge_side = if narrow { 32.0 } else { 36.0 };
                let (badge_rect, _) =
                    ui.allocate_exact_size(Vec2::splat(badge_side), Sense::hover());
                ui.painter().rect(
                    badge_rect,
                    CornerRadius::same(8),
                    Color32::from_rgb(0x14, 0x18, 0x22),
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    badge_rect.center(),
                    Align2::CENTER_CENTER,
                    format!("P{port}"),
                    mono_semibold(if narrow { 12.0 } else { 13.0 }),
                    TEXT_MUTED,
                );

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new("Open seat")
                            .font(ui_medium(if narrow { 13.0 } else { 14.0 }))
                            .color(TEXT_SECONDARY),
                    );
                    let hint = if gamepad {
                        "Press Y to copy invite link".to_owned()
                    } else if seated_count >= 2 {
                        format!("Share the invite link, or start with {seated_count} players.")
                    } else {
                        "Share the invite link to fill this controller port.".to_owned()
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(hint)
                                .font(ui_regular(if narrow { 10.5 } else { 11.5 }))
                                .color(TEXT_MUTED),
                        )
                        .truncate(),
                    );
                });

                if !gamepad && room.phase == RoomPhase::Lobby {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (label, is_sit) = if me_watching {
                            (format!("Sit P{port}"), true)
                        } else {
                            ("Invite".to_owned(), false)
                        };
                        let btn = ui.add(
                            egui::Button::new(
                                RichText::new(label)
                                    .font(ui_medium(12.0))
                                    .color(TEXT_SECONDARY),
                            )
                            .fill(Color32::from_rgb(0x15, 0x19, 0x23))
                            .stroke(Stroke::new(1.0, HAIRLINE))
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(62.0, 32.0)),
                        );
                        paint_focus_ring(ui, &btn);
                        zone.register(btn.id);
                        if btn.clicked() {
                            if is_sit {
                                commands.push(CouchCommand::RequestSeat { seat: Some(port) });
                            } else {
                                commands.push(CouchCommand::InvitePort { port });
                            }
                        }
                    });
                }
            });
        });
}

fn draw_spectators_strip(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    spectators: &[&RoomMember<'_>],
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let names: Vec<&str> = spectators.iter().map(|m| m.name).collect();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(
            RichText::new(format!("Watching: {}", names.join(", ")))
                .font(ui_regular(11.5))
                .color(TEXT_MUTED),
        );
        if room.phase == RoomPhase::Lobby && room.is_host {
            for member in spectators {
                if let Some(open_port) = (1u8..=4)
                    .find(|&p| !room.members.iter().any(|m| m.seat == Some(p)))
                {
                    let btn = ui.small_button(format!("Seat {} -> P{open_port}", member.name));
                    zone.register(btn.id);
                    if btn.clicked() {
                        commands.push(CouchCommand::AssignSeat {
                            member: member.id,
                            seat: Some(open_port),
                        });
                    }
                }
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_staging_left_footer(
    ui: &mut Ui,
    left_w: f32,
    room: &RoomInfo<'_>,
    seated_count: usize,
    ready_count: usize,
    narrow: bool,
    gamepad: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
    switch_to_library: &mut bool,
) {
    if let Some(reason) = room.start_block.filter(|_| room.is_host && room.phase == RoomPhase::Lobby)
    {
        ui.label(
            RichText::new(reason)
                .font(ui_regular(11.5))
                .color(TEXT_SECONDARY),
        );
        ui.add_space(6.0);
    }

    let secondary_h = 36.0;
    let mut draw_secondary_controls =
        |ui: &mut Ui, zone: &mut FocusZone, commands: &mut Vec<CouchCommand>| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if room.is_host && room.phase == RoomPhase::Lobby {
            let change = ui.add(
                egui::Button::new(
                    RichText::new("Change Game")
                        .font(ui_medium(12.5))
                        .color(TEXT),
                )
                .fill(RAIL_CARD_BG)
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(108.0, secondary_h)),
            );
            paint_focus_ring(ui, &change);
            if change.gained_focus() {
                change.scroll_to_me(None);
            }
            zone.register_with_rect(change.id, change.rect);
            if change.clicked() {
                *switch_to_library = true;
            }
        }

        // Single Host Cheats control at bottom of left column (never duplicated in header).
        let cheats_active = !room.cheat_labels.is_empty();
        let cheats_label = if cheats_active {
            format!("Host Cheats: On ({})", room.cheat_labels.len())
        } else {
            "Host Cheats: Off".to_owned()
        };
        let can_toggle_cheats = room.is_host
            && room.phase == RoomPhase::Lobby
            && (cheats_active || matches!(room.host_cheats, Some(Ok(_))));
        let cheats_btn = ui.add_enabled(
            can_toggle_cheats,
            egui::Button::new(
                RichText::new(cheats_label)
                    .font(ui_medium(12.5))
                    .color(if cheats_active { AMBER } else { TEXT_SECONDARY }),
            )
            .fill(if cheats_active {
                Color32::from_rgba_unmultiplied(229, 169, 60, 24)
            } else {
                RAIL_CARD_BG
            })
            .stroke(Stroke::new(
                1.0,
                if cheats_active {
                    Color32::from_rgba_unmultiplied(229, 169, 60, 110)
                } else {
                    HAIRLINE
                },
            ))
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(124.0, secondary_h)),
        );
        paint_focus_ring(ui, &cheats_btn);
        if cheats_btn.gained_focus() {
            cheats_btn.scroll_to_me(None);
        }
        zone.register_enabled_with_rect(cheats_btn.id, can_toggle_cheats, cheats_btn.rect);
        if cheats_btn.clicked() {
            commands.push(CouchCommand::SetHostCheats(!cheats_active));
        }
    };

    if gamepad {
        // Gamepad input adaptation: keep host Change Game + Host Cheats reachable
        // above the full-width Start Match (host) or Ready toggle (guest).
        match room.phase {
            RoomPhase::Lobby if room.is_host => {
                ui.horizontal_wrapped(|ui| {
                    draw_secondary_controls(ui, zone, commands);
                });
                ui.add_space(6.0);
                let can_start = room.start_block.is_none();
                let label = format!("Start Match ({seated_count} Players)");
                let (btn_rect, btn_resp) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 40.0),
                    if can_start {
                        Sense::CLICK | Sense::FOCUSABLE
                    } else {
                        Sense::hover()
                    },
                );
                let fill = if !can_start {
                    SURFACE_ELEVATED
                } else if btn_resp.hovered() {
                    Color32::WHITE
                } else {
                    CTA_BG
                };
                let fg = if can_start { CTA_FG } else { TEXT_MUTED };
                ui.painter()
                    .rect_filled(btn_rect, CornerRadius::same(10), fill);
                paint_focus_ring(ui, &btn_resp);
                zone.register_enabled(btn_resp.id, can_start);

                let font = ui_semibold(13.5);
                let text_w = ui
                    .painter()
                    .layout_no_wrap(label.clone(), font.clone(), fg)
                    .size()
                    .x;
                let badge_w = 20.0;
                let gap = 8.0;
                let start_x = btn_rect.center().x - (badge_w + gap + text_w) * 0.5;
                let cap_rect = Rect::from_center_size(
                    Pos2::new(start_x + badge_w * 0.5, btn_rect.center().y),
                    Vec2::splat(19.0),
                );
                ui.painter()
                    .circle_filled(cap_rect.center(), 9.5, Color32::from_rgb(0x16, 0x19, 0x22));
                ui.painter().text(
                    cap_rect.center(),
                    Align2::CENTER_CENTER,
                    "A",
                    mono_semibold(10.5),
                    CTA_BG,
                );
                ui.painter().text(
                    Pos2::new(start_x + badge_w + gap, btn_rect.center().y),
                    Align2::LEFT_CENTER,
                    label,
                    font,
                    fg,
                );
                if can_start && btn_resp.clicked() {
                    commands.push(CouchCommand::StartMatch);
                }
            }
            RoomPhase::Lobby => {
                let me = room.members.iter().find(|m| m.me);
                let is_ready = me.is_some_and(|m| m.ready);
                let can_ready = me.is_some_and(|m| {
                    m.seat.is_some() && (room.game.is_none() || m.game == MemberGame::Ready)
                });
                let label = if is_ready {
                    "Ready (Waiting for host)"
                } else {
                    "Ready Up"
                };
                let btn = ui.add_enabled(
                    can_ready,
                    egui::Button::new(
                        RichText::new(label)
                            .font(ui_semibold(13.0))
                            .color(if is_ready { CTA_FG } else { TEXT }),
                    )
                    .fill(if is_ready { READY } else { SURFACE_ELEVATED })
                    .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                    .corner_radius(CornerRadius::same(10))
                    .min_size(Vec2::new(ui.available_width(), 38.0)),
                );
                paint_focus_ring(ui, &btn);
                zone.register_enabled(btn.id, can_ready);
                if btn.clicked() {
                    commands.push(CouchCommand::SetReady(!is_ready));
                }
            }
            _ => {
                let label = if room.is_host {
                    "End Match"
                } else {
                    "Leave Match"
                };
                let btn = primary_button(ui, label);
                zone.register(btn.id);
                if btn.clicked() {
                    commands.push(CouchCommand::EndMatch);
                }
            }
        }
        return;
    }

    // Keyboard/Mouse footer: ALWAYS keep Change Game + Host Cheats + Start Match accessible;
    // stack cleanly onto two rows when left_w is narrow so nothing clips horizontally.
    let stack_footer = narrow || left_w < 480.0;

    let draw_primary_cta =
        |ui: &mut Ui, full_width: bool, zone: &mut FocusZone, commands: &mut Vec<CouchCommand>| {
        match room.phase {
            RoomPhase::Lobby if room.is_host => {
                let can_start = room.start_block.is_none();
                let label = format!("Start Match ({seated_count} Players)");
                let btn_w = if full_width {
                    ui.available_width()
                } else {
                    204.0
                };
                let (btn_rect, btn_resp) = ui.allocate_exact_size(
                    Vec2::new(btn_w, 40.0),
                    if can_start {
                        Sense::CLICK | Sense::FOCUSABLE
                    } else {
                        Sense::hover()
                    },
                );
                let fill = if !can_start {
                    SURFACE_ELEVATED
                } else if btn_resp.hovered() {
                    Color32::WHITE
                } else {
                    CTA_BG
                };
                let fg = if can_start { CTA_FG } else { TEXT_MUTED };
                ui.painter()
                    .rect_filled(btn_rect, CornerRadius::same(10), fill);
                paint_focus_ring(ui, &btn_resp);
                zone.register_enabled(btn_resp.id, can_start);

                let font = ui_semibold(13.5);
                let text_w = ui
                    .painter()
                    .layout_no_wrap(label.clone(), font.clone(), fg)
                    .size()
                    .x;
                let content_w = 10.0 + 8.0 + text_w;
                let start_x = if full_width {
                    btn_rect.center().x - content_w * 0.5
                } else {
                    btn_rect.left() + 16.0
                };
                let icon_rect = Rect::from_center_size(
                    Pos2::new(start_x + 5.0, btn_rect.center().y),
                    Vec2::splat(10.0),
                );
                paint_icon(ui.painter(), icon_rect, Icon::Play, fg);
                ui.painter().text(
                    Pos2::new(start_x + 18.0, btn_rect.center().y),
                    Align2::LEFT_CENTER,
                    label,
                    font,
                    fg,
                );
                if can_start && btn_resp.clicked() {
                    commands.push(CouchCommand::StartMatch);
                }
                if !full_width && ready_count > 0 && ready_count < seated_count {
                    ui.label(
                        RichText::new(format!("{ready_count}/{seated_count} ready"))
                            .font(mono_medium(11.0))
                            .color(TEXT_MUTED),
                    );
                }
            }
            RoomPhase::Lobby => {
                ui.label(
                    RichText::new("Waiting for host to start")
                        .font(ui_regular(12.5))
                        .color(TEXT_MUTED),
                );
            }
            _ => {
                let label = if room.is_host {
                    "End Match"
                } else {
                    "Leave Match"
                };
                let btn = primary_button(ui, label);
                zone.register(btn.id);
                if btn.clicked() {
                    commands.push(CouchCommand::EndMatch);
                }
            }
        }
    };

    if stack_footer {
        ui.horizontal_wrapped(|ui| {
            draw_secondary_controls(ui, zone, commands);
        });
        ui.add_space(8.0);
        draw_primary_cta(ui, true, zone, commands);
    } else {
        ui.horizontal(|ui| {
            draw_secondary_controls(ui, zone, commands);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                draw_primary_cta(ui, false, zone, commands);
            });
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_staging_chat_and_voice_card(
    ui: &mut Ui,
    width: f32,
    room: &RoomInfo<'_>,
    chat: &[ChatLine<'_>],
    chat_input: &mut String,
    staging: &mut RoomStagingState,
    narrow: bool,
    gamepad: bool,
    ptt_key_label: Option<&str>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut ptt_held = false;
    let pad = if narrow { 11 } else { 16 };
    let inner_w = (width - f32::from(pad) * 2.0 - 2.0).max(0.0);

    egui::Frame::new()
        .fill(Color32::from_rgb(0x10, 0x13, 0x1B))
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::same(pad))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing.y = 0.0;

            // Header: Room Chat left | N in room right.
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Room Chat")
                        .font(ui_semibold(if narrow { 13.0 } else { 14.0 }))
                        .color(TEXT),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{} in room", room.members.len()))
                            .font(mono_medium(11.0))
                            .color(TEXT_MUTED),
                    );
                });
            });
            ui.add_space(if narrow { 6.0 } else { 10.0 });

            // Scrollable chat messages: scale height to viewport so the voice
            // strip stays visible above the fold at 1280x720 in Couch & TV modes.
            let screen_h = ui.ctx().content_rect().height();
            let chat_h = if narrow || screen_h <= 520.0 {
                76.0
            } else if screen_h < 660.0 {
                136.0
            } else {
                240.0
            };
            if chat.is_empty() {
                ui.allocate_ui_with_layout(
                    Vec2::new(inner_w, chat_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.label(
                            RichText::new("No messages yet.")
                                .font(ui_regular(12.5))
                                .color(TEXT_MUTED),
                        );
                    },
                );
            } else {
                chat_lines_styled(ui, "fn64-lobby-chat", chat, chat_h, narrow);
            }

            if room.muted_by_host() {
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Chat and voice muted by host")
                        .font(ui_medium(11.5))
                        .color(ALERT),
                );
            }

            ui.add_space(if narrow { 7.0 } else { 10.0 });

            if gamepad {
                // Gamepad input mode: Quick Chat header + [RB] Send + 2x2 curated grid.
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Quick Chat")
                            .font(ui_medium(11.5))
                            .color(TEXT_MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new("Send")
                                .font(ui_regular(11.0))
                                .color(TEXT_MUTED),
                        );
                        egui::Frame::new()
                            .fill(Color32::from_rgb(0x1B, 0x20, 0x2C))
                            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                            .corner_radius(CornerRadius::same(5))
                            .inner_margin(egui::Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("RB")
                                        .font(mono_semibold(10.0))
                                        .color(TEXT),
                                );
                            });
                    });
                });
                ui.add_space(5.0);
                let pill_gap = 6.0;
                let pill_w = ((inner_w - pill_gap) * 0.5).floor().max(80.0);
                for row in 0..2 {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = pill_gap;
                        for col in 0..2 {
                            let idx = row * 2 + col;
                            let phrase = QUICK_CHAT_PHRASES[idx];
                            let selected = staging.quick_chat_index == idx;
                            let btn = ui.add_enabled(
                                !room.muted_by_host(),
                                egui::Button::new(
                                    RichText::new(phrase)
                                        .font(ui_medium(11.5))
                                        .color(if selected { TEXT } else { TEXT_SECONDARY }),
                                )
                                .fill(if selected {
                                    Color32::from_rgb(0x1A, 0x20, 0x2D)
                                } else {
                                    RAIL_CARD_BG
                                })
                                .stroke(Stroke::new(
                                    if selected { 1.5 } else { 1.0 },
                                    if selected { HOME_FOCUS_RING } else { HAIRLINE },
                                ))
                                .corner_radius(CornerRadius::same(8))
                                .min_size(Vec2::new(pill_w, 32.0)),
                            );
                            paint_focus_ring(ui, &btn);
                            zone.register_enabled(btn.id, btn.enabled());
                            if btn.clicked() {
                                staging.quick_chat_index = idx;
                                commands.push(CouchCommand::SendChat(phrase.to_owned()));
                            }
                        }
                    });
                    if row == 0 {
                        ui.add_space(5.0);
                    }
                }
            } else {
                // Keyboard/Mouse: 4 Quick-Chat chips + text composer ALWAYS available at every width.
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                    for (idx, phrase) in QUICK_CHAT_PHRASES.iter().enumerate() {
                        let chip = ui.add_enabled(
                            !room.muted_by_host(),
                            egui::Button::new(
                                RichText::new(*phrase)
                                    .font(ui_medium(11.5))
                                    .color(TEXT_SECONDARY),
                            )
                            .fill(Color32::from_rgb(0x17, 0x1B, 0x25))
                            .stroke(Stroke::new(1.0, HAIRLINE))
                            .corner_radius(CornerRadius::same(12))
                            .min_size(Vec2::new(0.0, 32.0)),
                        );
                        paint_focus_ring(ui, &chip);
                        zone.register_enabled(chip.id, chip.enabled());
                        if chip.clicked() {
                            staging.quick_chat_index = idx;
                            commands.push(CouchCommand::SendChat((*phrase).to_owned()));
                        }
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let send_w = 64.0;
                    let input_w = (inner_w - send_w - 8.0).max(120.0);
                    let field = ui.add_enabled(
                        !room.muted_by_host(),
                        egui::TextEdit::singleline(chat_input)
                            .hint_text("Message room...")
                            .margin(egui::Margin::symmetric(10, 8))
                            .desired_width(input_w)
                            .char_limit(CHAT_CHAR_LIMIT),
                    );
                    zone.register_text_edit(field.id, field.enabled());
                    let enter =
                        field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let can_send = !room.muted_by_host() && !chat_input.trim().is_empty();
                    let send = ui.add_enabled(
                        can_send,
                        egui::Button::new(
                            RichText::new("Send")
                                .font(ui_medium(12.5))
                                .color(if can_send { TEXT } else { TEXT_MUTED }),
                        )
                        .fill(Color32::from_rgb(0x1A, 0x20, 0x2C))
                        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(send_w, 34.0)),
                    );
                    paint_focus_ring(ui, &send);
                    zone.register_enabled(send.id, can_send);
                    if (enter || send.clicked()) && can_send {
                        commands.push(CouchCommand::SendChat(chat_input.trim().to_owned()));
                        chat_input.clear();
                        if enter {
                            field.request_focus();
                        }
                    }
                });
            }

            // Voice Strip at bottom of Chat card.
            if let Some(voice) = room.voice {
                ui.add_space(if narrow { 8.0 } else { 12.0 });
                ptt_held = draw_staging_voice_strip(
                    ui,
                    inner_w,
                    room,
                    voice,
                    narrow,
                    gamepad,
                    ptt_key_label,
                    zone,
                    commands,
                );
            }
        });

    ptt_held
}

#[allow(clippy::too_many_arguments)]
fn draw_voice_mode_segmented(
    ui: &mut Ui,
    total_w: f32,
    voice: VoiceState<'_>,
    current_mode: VoiceModeChoice,
    host_muted: bool,
    ptt_label: &str,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut ptt_held = false;
    egui::Frame::new()
        .fill(Color32::from_rgb(0x15, 0x19, 0x23))
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(egui::Margin::same(3))
        .show(ui, |ui| {
            let inner = (total_w - 8.0).max(180.0);
            ui.set_width(inner);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                let w_muted = ((inner - 6.0) * 0.27).floor().max(52.0);
                let w_ptt = ((inner - 6.0) * 0.43).floor().max(80.0);
                let w_open = (inner - 6.0 - w_muted - w_ptt).max(58.0);
                let segs = [
                    (VoiceModeChoice::Muted, "Muted", w_muted),
                    (VoiceModeChoice::PushToTalk, ptt_label, w_ptt),
                    (VoiceModeChoice::OpenMic, "Open Mic", w_open),
                ];
                for (mode, label, w) in segs {
                    let active = current_mode == mode;
                    let is_ptt = mode == VoiceModeChoice::PushToTalk;
                    let enabled = !host_muted || mode == VoiceModeChoice::Muted;
                    let mut button = egui::Button::new(
                        RichText::new(label)
                            .font(ui_semibold(11.5))
                            .color(if active { CTA_FG } else { TEXT_SECONDARY }),
                    )
                    .fill(if active {
                        CTA_BG
                    } else {
                        Color32::TRANSPARENT
                    })
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(w, 32.0));
                    if is_ptt {
                        button = button.sense(Sense::click_and_drag());
                    }
                    let resp = ui.add_enabled(enabled, button);
                    paint_focus_ring(ui, &resp);
                    zone.register_enabled(resp.id, resp.enabled());
                    if is_ptt && active && !host_muted && !voice.deafened {
                        ptt_held = talk_held(&resp);
                    }
                    if resp.clicked() && !active {
                        match mode {
                            VoiceModeChoice::Muted => {
                                commands.push(CouchCommand::SetVoiceMode(VoiceModeChoice::Muted));
                                if !voice.muted {
                                    commands.push(CouchCommand::SetMuted(true));
                                }
                            }
                            VoiceModeChoice::PushToTalk => {
                                if voice.muted {
                                    commands.push(CouchCommand::SetMuted(false));
                                }
                                commands
                                    .push(CouchCommand::SetVoiceMode(VoiceModeChoice::PushToTalk));
                            }
                            VoiceModeChoice::OpenMic => {
                                if voice.muted {
                                    commands.push(CouchCommand::SetMuted(false));
                                }
                                commands
                                    .push(CouchCommand::SetVoiceMode(VoiceModeChoice::OpenMic));
                            }
                        }
                    }
                }
            });
        });
    ptt_held
}

fn draw_voice_input_device_picker(
    ui: &mut Ui,
    voice: VoiceState<'_>,
    combo_w: f32,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum MicChoice {
        Default,
        SavedUnavailable,
        Device(usize),
        Refresh,
    }

    let mut choices: Vec<(MicChoice, String)> = Vec::with_capacity(voice.input_devices.len() + 3);
    choices.push((MicChoice::Default, "Default mic".to_owned()));
    let mut current = MicChoice::Default;
    let mut found_saved = false;
    for (idx, &device) in voice.input_devices.iter().enumerate() {
        if voice.input_device == Some(device) {
            current = MicChoice::Device(idx);
            found_saved = true;
        }
        choices.push((MicChoice::Device(idx), device.to_owned()));
    }
    if let Some(saved) = voice
        .input_device
        .filter(|s| !s.is_empty() && !found_saved)
    {
        current = MicChoice::SavedUnavailable;
        choices.insert(
            1,
            (
                MicChoice::SavedUnavailable,
                format!("{saved} (unavailable)"),
            ),
        );
    }
    choices.push((MicChoice::Refresh, "Refresh microphones".to_owned()));
    let choice_refs: Vec<(MicChoice, &str)> = choices
        .iter()
        .map(|(choice, label)| (*choice, label.as_str()))
        .collect();

    let combo_id = ui.make_persistent_id("fn64-voice-input-device");
    let was_open_id = combo_id.with("was_open");
    let was_open = ui.data(|data| data.get_temp::<bool>(was_open_id).unwrap_or(false));
    let (picked, is_open) = ui
        .allocate_ui_with_layout(
            Vec2::new(combo_w.max(120.0), 34.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(combo_w.max(120.0));
                form_select_row_state(
                    ui,
                    "fn64-voice-input-device",
                    current,
                    &choice_refs,
                    true,
                    Some(zone),
                )
            },
        )
        .inner;
    if let Some(choice) = picked {
        match choice {
            MicChoice::Default => commands.push(CouchCommand::SetVoiceInputDevice(None)),
            MicChoice::SavedUnavailable => {}
            MicChoice::Device(idx) => {
                if let Some(&device) = voice.input_devices.get(idx) {
                    commands.push(CouchCommand::SetVoiceInputDevice(Some(device.to_owned())));
                }
            }
            MicChoice::Refresh => commands.push(CouchCommand::RefreshVoiceInputDevices),
        }
    }
    if is_open && !was_open {
        commands.push(CouchCommand::RefreshVoiceInputDevices);
    }
    ui.data_mut(|data| data.insert_temp(was_open_id, is_open));
}

#[allow(clippy::too_many_arguments)]
fn draw_staging_voice_strip(
    ui: &mut Ui,
    width: f32,
    room: &RoomInfo<'_>,
    voice: VoiceState<'_>,
    narrow: bool,
    gamepad: bool,
    ptt_key_label: Option<&str>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let host_muted = room.muted_by_host();
    let ptt_key = ptt_key_label.filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("off"));
    let current_mode = if voice.muted {
        VoiceModeChoice::Muted
    } else {
        voice.mode
    };
    let mut ptt_held = false;
    let stacked_voice = narrow || width < 380.0;

    if stacked_voice {
        // Narrow layout: Row 1 = speaking indicator + PTT cap + RMS meter | Deafen;
        // Row 2 = full-width Muted / Push-to-Talk / Open Mic mode selector (ALWAYS interactive);
        // Row 3 (non-gamepad lobby) = Mic input device picker.
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 7.0;
            paint_speaking_dot(ui, voice.local_speaking || voice.ptt_active);
            let ptt_cap = if gamepad { Some("L3") } else { ptt_key };
            if let Some(cap) = ptt_cap {
                egui::Frame::new()
                    .fill(Color32::from_rgb(0x1B, 0x20, 0x2C))
                    .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                    .corner_radius(CornerRadius::same(5))
                    .inner_margin(egui::Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.label(RichText::new(cap).font(mono_semibold(10.0)).color(TEXT));
                    });
            }
            paint_rms_meter(
                ui,
                voice.local_level_pct,
                6,
                !voice.muted && !voice.deafened && current_mode != VoiceModeChoice::Muted,
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let deafen = ui.add(
                    egui::Button::new(
                        RichText::new("Deafen")
                            .font(ui_medium(12.0))
                            .color(if voice.deafened { CTA_FG } else { TEXT_SECONDARY }),
                    )
                    .fill(if voice.deafened {
                        CTA_BG
                    } else {
                        Color32::from_rgb(0x18, 0x1D, 0x28)
                    })
                    .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(72.0, 32.0)),
                );
                paint_focus_ring(ui, &deafen);
                zone.register(deafen.id);
                if deafen.clicked() {
                    commands.push(CouchCommand::SetDeafened(!voice.deafened));
                }
            });
        });

        ui.add_space(6.0);
        ptt_held = draw_voice_mode_segmented(
            ui,
            width,
            voice,
            current_mode,
            host_muted,
            "Push-to-Talk",
            zone,
            commands,
        );

        if !gamepad && room.phase == RoomPhase::Lobby {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new("Mic")
                        .font(ui_regular(11.5))
                        .color(TEXT_MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let combo_w = (width - 42.0).clamp(120.0, 220.0);
                    draw_voice_input_device_picker(ui, voice, combo_w, zone, commands);
                });
            });
        }

        if let Some(status) = voice.status {
            ui.add_space(4.0);
            ui.label(RichText::new(status).font(ui_regular(11.0)).color(AMBER));
        }

        return ptt_held;
    }

    // Wide Row 1: Segmented Muted | Push-to-Talk [V] | Open Mic + Deafen.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let deafen_w = 72.0;
        let seg_total_w = (width - deafen_w - 8.0).max(200.0);
        let ptt_label = match ptt_key {
            Some(key) if !gamepad => format!("Push-to-Talk  {key}"),
            _ => "Push-to-Talk".to_owned(),
        };
        ptt_held = draw_voice_mode_segmented(
            ui,
            seg_total_w,
            voice,
            current_mode,
            host_muted,
            &ptt_label,
            zone,
            commands,
        );

        let deafen = ui.add(
            egui::Button::new(
                RichText::new("Deafen")
                    .font(ui_medium(12.0))
                    .color(if voice.deafened { CTA_FG } else { TEXT_SECONDARY }),
            )
            .fill(if voice.deafened {
                CTA_BG
            } else {
                Color32::from_rgb(0x18, 0x1D, 0x28)
            })
            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
            .corner_radius(CornerRadius::same(9))
            .min_size(Vec2::new(deafen_w, 38.0)),
        );
        paint_focus_ring(ui, &deafen);
        zone.register(deafen.id);
        if deafen.clicked() {
            commands.push(CouchCommand::SetDeafened(!voice.deafened));
        }
    });

    ui.add_space(10.0);

    // Wide Row 2: Mic + 12-segment solid-rect RMS level meter | Input Device selector.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(
            RichText::new("Mic")
                .font(ui_regular(11.5))
                .color(TEXT_MUTED),
        );
        paint_rms_meter(
            ui,
            voice.local_level_pct,
            12,
            !voice.muted && !voice.deafened && current_mode != VoiceModeChoice::Muted,
        );

        if !gamepad && room.phase == RoomPhase::Lobby {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                draw_voice_input_device_picker(ui, voice, 148.0, zone, commands);
            });
        }
    });

    if let Some(status) = voice.status {
        ui.add_space(4.0);
        ui.label(RichText::new(status).font(ui_regular(11.0)).color(AMBER));
    }

    ptt_held
}

/// Pure-gamepad footer legend for Couch TV `1.5x` staging (zero N64 `Z`/`LT` collision).
fn draw_couch_staging_footer_hints(
    ui: &mut Ui,
    room: &RoomInfo<'_>,
    glyph_set: InputGlyphSet,
    ptt_key_label: Option<&str>,
) {
    let ptt_key = ptt_key_label.filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("off"));
    let mut hints: Vec<(&str, &str)> = Vec::with_capacity(6);
    if glyph_set.is_gamepad() {
        hints.extend_from_slice(&[
            ("A", if room.is_host { "Start Match" } else { "Ready" }),
            ("X", "Peer Options"),
            ("Y", "Copy Link"),
            ("L3", "Push-to-Talk"),
            ("RB", "Quick Chat"),
            ("B", "Leave"),
        ]);
    } else {
        hints.push(("Enter", if room.is_host { "Start Match" } else { "Ready" }));
        hints.push(("X", "Peer Options"));
        hints.push(("Y", "Copy Link"));
        if let Some(key) = ptt_key {
            hints.push((key, "Push-to-Talk"));
        }
        hints.push(("Q", "Quick Chat"));
        hints.push(("Esc", "Leave"));
    }

    let (row_rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::hover());
    let painter = ui.painter();
    let cap_font = mono_semibold(9.5);
    let lbl_font = ui_regular(11.0);
    let mut item_widths = Vec::with_capacity(hints.len());
    for &(cap, label) in &hints {
        let cap_w = (painter
            .layout_no_wrap(cap.to_owned(), cap_font.clone(), TEXT)
            .size()
            .x
            + 10.0)
            .max(18.0);
        let lbl_w = painter
            .layout_no_wrap(label.to_owned(), lbl_font.clone(), TEXT_MUTED)
            .size()
            .x;
        item_widths.push((cap_w, lbl_w));
    }
    let gap = 14.0;
    let hint_count = hints.len();
    let total_w: f32 = item_widths.iter().map(|(cw, lw)| cw + 5.0 + lw).sum::<f32>()
        + gap * (hint_count.saturating_sub(1) as f32);
    let mut x = row_rect.center().x - total_w * 0.5;
    let cy = row_rect.center().y;
    for (idx, ((cap, label), (cap_w, lbl_w))) in hints.into_iter().zip(item_widths).enumerate() {
        let is_circle = glyph_set.is_gamepad() && cap.len() == 1;
        let cap_rect = Rect::from_center_size(Pos2::new(x + cap_w * 0.5, cy), Vec2::new(cap_w, 17.0));
        painter.rect(
            cap_rect,
            CornerRadius::same(if is_circle { 9 } else { 4 }),
            Color32::from_rgb(0x18, 0x1D, 0x28),
            Stroke::new(1.0, HAIRLINE_STRONG),
            StrokeKind::Inside,
        );
        painter.text(
            cap_rect.center(),
            Align2::CENTER_CENTER,
            cap,
            cap_font.clone(),
            TEXT,
        );
        painter.text(
            Pos2::new(cap_rect.right() + 5.0, cy),
            Align2::LEFT_CENTER,
            label,
            lbl_font.clone(),
            TEXT_MUTED,
        );
        x += cap_w + 5.0 + lbl_w;
        if idx + 1 < hint_count {
            painter.circle_filled(Pos2::new(x + gap * 0.5, cy), 1.2, TEXT_MUTED);
            x += gap;
        }
    }
}

/// Click-through, non-interactive In-Game Playing HUD (`ingame-playing-1280x760.png`):
/// - Top-right active-speaker pill (when anyone is speaking).
/// - Top-center amber stall attribution pill (when lockstep is paused on a peer).
/// - Bottom-left 3-line fading chat toasts (strictly `interactable(false)` so
///   mouse clicks and controller inputs pass straight through).
///
/// Never painted when the Paused `Esc` Rail is open (zero competing toasts).
pub(super) fn draw_playing_hud(
    ctx: &egui::Context,
    screen: Rect,
    snapshot: &GameSnapshot<'_>,
    quick_chat_open: bool,
) {
    let Some(room) = &snapshot.room else {
        return;
    };

    // 1. Top-right active-speaker pill (strictly non-interactive).
    if let Some(voice) = room.voice {
        let active_speaker = room
            .members
            .iter()
            .find(|m| !m.me && voice.peer(m.id).speaking)
            .or_else(|| {
                voice
                    .local_speaking
                    .then(|| room.members.iter().find(|m| m.me))
                    .flatten()
            });
        if let Some(speaker) = active_speaker {
            let level = if speaker.me {
                voice.local_level_pct
            } else {
                voice.peer(speaker.id).level_pct
            };
            egui::Area::new(Id::new("fn64-ingame-speaker-hud"))
                .order(egui::Order::Foreground)
                .interactable(false)
                .fade_in(false)
                .anchor(Align2::RIGHT_TOP, Vec2::new(-16.0, 14.0))
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(11, 13, 18, 224))
                        .stroke(Stroke::new(1.2, READY))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 7.0;
                                paint_speaking_bars(ui, level);
                                if let Some(port) = speaker.seat {
                                    paint_port_tag(ui, port, true);
                                }
                                ui.label(
                                    RichText::new(speaker.name)
                                        .font(ui_semibold(12.5))
                                        .color(TEXT),
                                );
                                if let Some(ping) = speaker.ping_ms {
                                    ui.label(
                                        RichText::new(format!("{ping} ms"))
                                            .font(mono_medium(11.0))
                                            .color(TEXT_MUTED),
                                    );
                                }
                            });
                        });
                });
        }
    }

    // 2. Top-center lockstep stall attribution pill (strictly non-interactive).
    if let Some(stall) = room.stall_text.filter(|s| !s.is_empty()) {
        egui::Area::new(Id::new("fn64-ingame-stall-hud"))
            .order(egui::Order::Foreground)
            .interactable(false)
            .fade_in(false)
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 14.0))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(11, 13, 18, 232))
                    .stroke(Stroke::new(1.2, BUILDING))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(12, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            status_dot(ui, BUILDING);
                            ui.label(
                                RichText::new(stall)
                                    .font(ui_medium(12.0))
                                    .color(TEXT),
                            );
                        });
                    });
            });
    }

    // 3. Bottom-left 3-line fading chat toasts (strictly click-through `interactable(false)`).
    let now_secs = if snapshot.now_unix_secs > 0 {
        snapshot.now_unix_secs
    } else {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    };
    let mut visible_toasts: Vec<(&ChatLine<'_>, f32)> = Vec::new();
    let mut needs_fade_repaint = false;
    for line in snapshot.chat.iter().rev() {
        if line.text.trim().is_empty() {
            continue;
        }
        let alpha = if line.received_at_unix_secs == 0 || now_secs == 0 {
            1.0
        } else {
            let age = now_secs.saturating_sub(line.received_at_unix_secs) as f32;
            if age >= TOAST_TOTAL_SECS {
                continue;
            }
            if age > TOAST_FULL_SECS {
                needs_fade_repaint = true;
                (1.0 - (age - TOAST_FULL_SECS) / (TOAST_TOTAL_SECS - TOAST_FULL_SECS))
                    .clamp(0.0, 1.0)
            } else {
                1.0
            }
        };
        visible_toasts.push((line, alpha));
        if visible_toasts.len() >= TOAST_MAX_LINES {
            break;
        }
    }
    visible_toasts.reverse();

    if needs_fade_repaint {
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
    }

    if !visible_toasts.is_empty() {
        let bottom_offset = if quick_chat_open {
            -104.0
        } else if !room.cheat_labels.is_empty() {
            -50.0
        } else {
            -16.0
        };
        let max_w = (screen.width() * 0.44).clamp(240.0, 420.0);
        egui::Area::new(Id::new("fn64-ingame-chat-toasts"))
            .order(egui::Order::Foreground)
            .interactable(false)
            .fade_in(false)
            .anchor(Align2::LEFT_BOTTOM, Vec2::new(16.0, bottom_offset))
            .show(ctx, |ui| {
                ui.set_max_width(max_w);
                ui.spacing_mut().item_spacing.y = 5.0;
                for (line, alpha) in visible_toasts {
                    let bg_alpha = (214.0 * alpha).round() as u8;
                    let stroke_alpha = (28.0 * alpha).round() as u8;
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(11, 13, 18, bg_alpha))
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(255, 255, 255, stroke_alpha),
                        ))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(9, 5))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if let Some(port) = line.seat {
                                    paint_port_tag(ui, port, true);
                                }
                                if !line.author.is_empty() {
                                    ui.label(
                                        RichText::new(line.author)
                                            .font(ui_semibold(12.0))
                                            .color(TEXT.gamma_multiply(alpha)),
                                    );
                                }
                                ui.label(
                                    RichText::new(line.text)
                                        .font(ui_regular(12.0))
                                        .color(TEXT_SECONDARY.gamma_multiply(alpha)),
                                );
                            });
                        });
                }
            });
    }
}

/// Ephemeral inline Quick-Chat composer overlay during active play.
/// Returns `(should_close, panel_rect)` so the caller can close the composer
/// after sending/cancelling and consume pointer clicks over the panel before
/// game mouse capture sees them.
pub(super) fn draw_quick_chat_overlay(
    ctx: &egui::Context,
    room: &RoomInfo<'_>,
    input: &mut String,
    request_focus: bool,
    commands: &mut Vec<CouchCommand>,
) -> (bool, Rect) {
    let mut close = false;
    let muted = room.muted_by_host();
    let area = egui::Area::new(Id::new("fn64-ingame-quick-chat"))
        .order(egui::Order::Foreground)
        .interactable(true)
        .fade_in(false)
        .anchor(Align2::LEFT_BOTTOM, Vec2::new(16.0, -16.0))
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(11, 13, 18, 238))
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(356.0);
                    ui.spacing_mut().item_spacing.y = 6.0;
                    // Quick-chat 1-4 phrase pills
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        for (idx, phrase) in QUICK_CHAT_PHRASES.iter().enumerate() {
                            let label = format!("{} {phrase}", idx + 1);
                            let chip = ui.add_enabled(
                                !muted,
                                egui::Button::new(
                                    RichText::new(label)
                                        .font(ui_medium(11.0))
                                        .color(TEXT_SECONDARY),
                                )
                                .fill(Color32::from_rgb(0x18, 0x1D, 0x28))
                                .stroke(Stroke::new(1.0, HAIRLINE))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(0.0, 22.0)),
                            );
                            if chip.clicked() {
                                commands.push(CouchCommand::SendChat((*phrase).to_owned()));
                                input.clear();
                                close = true;
                            }
                        }
                    });

                    // Intercept unmodified digit 1-4 shortcuts BEFORE TextEdit
                    // consumes the character into `input` when the buffer is empty.
                    let quick_digit = (!muted && !close && input.is_empty()).then(|| {
                        ui.input(|i| {
                            let no_mods = !i.modifiers.ctrl
                                && !i.modifiers.command
                                && !i.modifiers.alt
                                && !i.modifiers.shift;
                            if no_mods {
                                if i.key_pressed(egui::Key::Num1) {
                                    return Some(0);
                                } else if i.key_pressed(egui::Key::Num2) {
                                    return Some(1);
                                } else if i.key_pressed(egui::Key::Num3) {
                                    return Some(2);
                                } else if i.key_pressed(egui::Key::Num4) {
                                    return Some(3);
                                }
                            }
                            for ev in &i.events {
                                if let egui::Event::Text(text) = ev {
                                    match text.as_str() {
                                        "1" => return Some(0),
                                        "2" => return Some(1),
                                        "3" => return Some(2),
                                        "4" => return Some(3),
                                        _ => {}
                                    }
                                }
                            }
                            None
                        })
                    })
                    .flatten();
                    if let Some(idx) = quick_digit {
                        commands.push(CouchCommand::SendChat(
                            QUICK_CHAT_PHRASES[idx].to_owned(),
                        ));
                        input.clear();
                        close = true;
                    }

                    // Singleline TextEdit: Enter sends & closes, Esc cancels & closes.
                    let mut closing_scratch = String::new();
                    let buf: &mut String = if close {
                        &mut closing_scratch
                    } else {
                        &mut *input
                    };
                    let field = ui.add_enabled(
                        !muted,
                        egui::TextEdit::singleline(buf)
                            .id_source("fn64-ingame-quick-chat-input")
                            .hint_text(if muted {
                                "Chat muted by host"
                            } else {
                                "Quick chat... (Enter send, Esc cancel)"
                            })
                            .margin(egui::Margin::symmetric(9, 6))
                            .desired_width(f32::INFINITY)
                            .char_limit(CHAT_CHAR_LIMIT),
                    );
                    if request_focus && !muted && !close {
                        field.request_focus();
                    }
                    if !close && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        input.clear();
                        close = true;
                    } else if !close && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        let text = input.trim();
                        if !text.is_empty() && !muted {
                            commands.push(CouchCommand::SendChat(text.to_owned()));
                        }
                        input.clear();
                        close = true;
                    }
                });
        });
    (close, area.response.rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::couch::theme::apply_couch_theme;

    fn find_unclipped_text_center(
        shapes: &[egui::epaint::ClippedShape],
        needle: &str,
    ) -> Option<Pos2> {
        fn walk(shape: &egui::Shape, needle: &str) -> Option<Pos2> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == needle => {
                    Some(t.visual_bounding_rect().center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| walk(&c.shape, needle))
    }

    #[test]
    fn voice_input_picker_shows_unplugged_saved_device_and_allows_switching_to_default() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let devices = ["Built-in Microphone"];
        let voice = VoiceState {
            input_device: Some("USB Podcast Mic"),
            input_devices: &devices,
            ..VoiceState::default()
        };

        let run_pass = |events: Vec<egui::Event>| -> (egui::FullOutput, Vec<CouchCommand>) {
            let mut cmds = Vec::new();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let mut zone = FocusZone::new(FocusZoneId::QUICK_ROOM);
                    draw_voice_input_device_picker(ui, voice, 280.0, &mut zone, &mut cmds);
                });
            });
            out.textures_delta.clear();
            (out, cmds)
        };

        let (initial, _) = run_pass(vec![]);
        let saved_pos = find_unclipped_text_center(&initial.shapes, "USB Podcast Mic (unavailable)")
            .expect("unplugged saved mic must display with (unavailable) instead of Default mic");

        // Open the dropdown by clicking the closed select row.
        let click = |pos: Pos2| {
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
        };
        let (_, _) = run_pass(click(saved_pos));
        let (opened, _) = run_pass(vec![]);
        let default_pos = find_unclipped_text_center(&opened.shapes, "Default mic")
            .expect("Default mic option must appear in open dropdown");

        // Selecting Default mic from the unavailable saved device genuinely emits SetVoiceInputDevice(None).
        let (_, cmds) = run_pass(click(default_pos));
        assert!(
            cmds.contains(&CouchCommand::SetVoiceInputDevice(None)),
            "switching from an unavailable saved mic to Default mic must emit SetVoiceInputDevice(None), got {cmds:?}"
        );
    }
}

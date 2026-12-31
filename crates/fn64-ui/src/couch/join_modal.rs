//! Frictionless Join Online Room modal (`#1272`/`#1254`/`#1256`).
//!
//! Features:
//! - Paste anything (bare 6-char room code, `https://fn64.app/join/<CODE>#key=<KEY>`,
//!   `fn64://join/<CODE>#key=<KEY>`, or pasted chat prose containing an explicit URL).
//! - Local security pre-validation mirroring `fn64-net::room::Invite` (512-byte cap,
//!   strict RFC 3986 percent-decode, `#key=` fragment privacy, `wss://` / loopback
//!   `ws://` relay allowlist, zero prose scraping).
//! - Mandatory amber Custom Relay confirmation gate before any non-default relay
//!   connection can proceed.
//! - Preflight summary (Exact ROM Match / plain-English ROM mismatch + `Locate ROM…`,
//!   Region & Ping, Seats & Delay, Voice & host-save disclosure).
//! - Open Rooms quick list filtered to library matches.
//! - Full [`FocusZone`] registration (`FocusZoneId::JOIN_MODAL`) and single-device-pure
//!   dynamic glyphs via [`InputGlyphSet`].

use egui::{Color32, CornerRadius, Id, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::glyphs::{paint_glyph_cap, UiAction};
use super::model::{
    CouchCommand, CouchHomeSnapshot, InvitePreflightUi, OpenRoomItem, PreflightCheckKind,
    PreflightCheckStatus, PRODUCTION_RELAY_URL,
};
use super::theme::{
    display_font, mono_medium, ui_medium, ui_regular, ui_semibold, ALERT, BUILDING, CANVAS,
    HAIRLINE, HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED,
    TEXT_SECONDARY,
};
use super::widgets::{
    child_at, form_primary_button, form_secondary_button, form_text_input_id,
    form_text_input_with_layouter, hline, paint_focus_ring, status_dot, FormTextInputOptions,
};

const MAX_INVITE_BYTES: usize = 512;
const WEB_JOIN_PREFIX: &str = "https://fn64.app/join/";
const NATIVE_JOIN_PREFIX: &str = "fn64://join/";
const LEGACY_ROOM_PREFIX: &str = "fn64://room/";

/// Persistent UI state for the Frictionless Join Room modal.
#[derive(Debug, Default)]
pub struct JoinModalState {
    pub input: String,
    pub confirmed_custom_relay: Option<String>,
    pub last_preflight_input: String,
    pub spectator_requested: bool,
    pub focus: FocusGraph,
}

impl JoinModalState {
    pub fn focus_graph(&self) -> &FocusGraph {
        &self.focus
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InvitePrivacy {
    Open,
    AccessKey,
    EndToEnd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedPreview {
    pub(super) code: String,
    privacy: InvitePrivacy,
    pub(super) relay_host: Option<String>,
    pub(super) is_custom_relay: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PreviewResult {
    Empty,
    Valid(ParsedPreview),
    TooLong,
    QueryKeyRejected,
    UnsafeRelay,
    Unrecognized,
}

pub(super) fn preview_error_message(preview: &PreviewResult) -> Option<&'static str> {
    match preview {
        PreviewResult::Empty | PreviewResult::Valid(_) => None,
        PreviewResult::TooLong => Some("Invite is too long. Try the 6-char room code."),
        PreviewResult::QueryKeyRejected => {
            Some("Link exposes a private key in query params. Ask host for a new link.")
        }
        PreviewResult::UnsafeRelay => {
            Some("Unsafe relay address. Use wss:// or localhost ws://.")
        }
        PreviewResult::Unrecognized => {
            Some("Enter a 6-character room code or paste a valid fn64 invite link.")
        }
    }
}

// Mask even rejected or incomplete links. One bullet per character keeps egui's
// cursor and selection offsets aligned with the original edit buffer.
fn masked_invite(raw: &str) -> String {
    let mut display = String::with_capacity(raw.len());
    let mut name_start = 0;
    let mut masking = false;
    let mut i = 0;
    while let Some(c) = raw[i..].chars().next() {
        // Recognize escaped punctuation without decoding the displayed text.
        let (symbol, width) = match raw[i..].get(..3) {
            Some("%23") => ('#', 3),
            Some("%26") => ('&', 3),
            Some("%3F" | "%3f") => ('?', 3),
            Some("%3B" | "%3b") => (';', 3),
            Some("%3D" | "%3d") => ('=', 3),
            _ => (c, c.len_utf8()),
        };
        let mut end = i + width;
        if matches!(symbol, '?' | '#' | '&' | ';') || (masking && c.is_whitespace()) {
            name_start = end;
            masking = false;
        }
        if masking {
            display.extend(raw[i..end].chars().map(|_| '•'));
        } else {
            if symbol == '=' {
                masking = raw[name_start..i]
                    .split_whitespace()
                    .next_back()
                    .and_then(percent_decode_strict)
                    .is_some_and(|name| {
                        let name = name.trim_ascii();
                        name.eq_ignore_ascii_case("key") || name.eq_ignore_ascii_case("psk")
                    });
                if masking {
                    end = raw.len() - raw[end..].trim_ascii_start().len();
                }
                name_start = end;
            }
            display.push_str(&raw[i..end]);
        }
        i = end;
    }
    display
}

pub(super) fn invite_layout(
    ui: &Ui,
    buffer: &dyn egui::TextBuffer,
    _width: f32,
) -> std::sync::Arc<egui::Galley> {
    let job = egui::text::LayoutJob::simple_singleline(
        masked_invite(buffer.as_str()),
        egui::FontSelection::default().resolve(ui.style()),
        Color32::PLACEHOLDER,
    );
    ui.painter().layout_job(job)
}

pub(super) fn invite_layout_mono(
    ui: &Ui,
    buffer: &dyn egui::TextBuffer,
    _width: f32,
) -> std::sync::Arc<egui::Galley> {
    let job = egui::text::LayoutJob::simple_singleline(
        masked_invite(buffer.as_str()),
        mono_medium(12.5),
        Color32::PLACEHOLDER,
    );
    ui.painter().layout_job(job)
}

/// Render the Join Room modal when open. Returns `true` when this modal painted
/// over the current view (`snapshot.join_modal_open == true`).
pub fn draw(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    state: &mut JoinModalState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    if !snapshot.join_modal_open {
        return false;
    }

    state.focus.begin_frame();
    let mut zone = FocusZone::new(FocusZoneId::JOIN_MODAL);

    let screen = ui.ctx().content_rect();
    let modal_w = (screen.width() - 32.0)
        .min(620.0)
        .max(320.0)
        .min(screen.width());
    let modal_h = (screen.height() - 32.0)
        .min(680.0)
        .max(260.0)
        .min(screen.height());
    let modal_rect = Rect::from_center_size(screen.center(), Vec2::new(modal_w, modal_h));

    let default_relay = if snapshot.relay_url.trim().is_empty() {
        PRODUCTION_RELAY_URL
    } else {
        snapshot.relay_url.trim()
    };

    // Paint the dim backdrop AND the centered modal card inside a single
    // Foreground Area so clicking the scrim absorbs clicks outside the card
    // (blocking Home/Multiplayer/FTUE underneath) without ever elevating a
    // separate backdrop layer above the modal card itself.
    egui::Area::new(Id::new("fn64-join-modal-layer"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .fade_in(false)
        .show(ui.ctx(), |ui| {
            ui.set_min_size(screen.size());
            ui.set_max_size(screen.size());
            let full_rect = Rect::from_min_size(screen.min, screen.size());
            ui.painter().rect_filled(
                full_rect,
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(6, 7, 10, 204),
            );
            // Register click-absorbing scrim strips strictly around `modal_rect`
            // so outside clicks never pass through to underlying Home/FTUE
            // controls and never interfere with modal controls inside the card.
            let strips = [
                (
                    "fn64-join-modal-scrim-top",
                    Rect::from_min_max(full_rect.min, egui::pos2(full_rect.right(), modal_rect.top())),
                ),
                (
                    "fn64-join-modal-scrim-bottom",
                    Rect::from_min_max(
                        egui::pos2(full_rect.left(), modal_rect.bottom()),
                        full_rect.max,
                    ),
                ),
                (
                    "fn64-join-modal-scrim-left",
                    Rect::from_min_max(
                        egui::pos2(full_rect.left(), modal_rect.top()),
                        egui::pos2(modal_rect.left(), modal_rect.bottom()),
                    ),
                ),
                (
                    "fn64-join-modal-scrim-right",
                    Rect::from_min_max(
                        egui::pos2(modal_rect.right(), modal_rect.top()),
                        egui::pos2(full_rect.right(), modal_rect.bottom()),
                    ),
                ),
            ];
            for (salt, strip) in strips {
                if strip.is_positive() {
                    // Absorb outside pointer clicks without registering the
                    // invisible scrim strips as keyboard/gamepad focus targets.
                    let _ = ui.interact(strip, Id::new(salt), Sense::CLICK);
                }
            }

            ui.painter().rect(
                modal_rect,
                CornerRadius::same(14),
                SURFACE_ELEVATED,
                Stroke::new(1.0, HAIRLINE_STRONG),
                StrokeKind::Inside,
            );
            let inner = modal_rect.shrink2(Vec2::new(22.0, 16.0));
            let footer_h = 54.0;
            let split_y = (inner.bottom() - footer_h).max(inner.top());
            let body_rect = Rect::from_min_max(inner.min, egui::pos2(inner.right(), split_y));
            let footer_rect =
                Rect::from_min_max(egui::pos2(inner.left(), split_y), inner.max);

            let mut enter_pressed = false;
            let mut preview = PreviewResult::Empty;
            let mut custom_relay_unconfirmed = false;

            let mut content_ui = child_at(ui, body_rect);
            egui::ScrollArea::vertical()
                .id_salt("fn64-join-modal-scroll")
                .auto_shrink([false, false])
                .show(&mut content_ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 10.0;

                    // Header row.
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(
                                RichText::new("Join Online Room")
                                    .font(display_font(22.0))
                                    .color(TEXT),
                            );
                            ui.label(
                                RichText::new(
                                    "Paste an invite link or enter a six-character room code.",
                                )
                                .font(ui_regular(12.5))
                                .color(TEXT_MUTED),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                            let close_cap = paint_glyph_cap(ui, snapshot.glyph_set, UiAction::Back);
                            let close_click = ui.interact(
                                close_cap.rect,
                                Id::new("join-modal-close"),
                                Sense::click(),
                            );
                            zone.register(close_click.id);
                            if close_click.clicked() {
                                commands.push(CouchCommand::CloseJoinModal);
                            }
                        });
                    });

                    // Input bar + Check button.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let input_w = (ui.available_width() - 96.0).max(180.0);
                        let input_id = form_text_input_id(ui, "join-modal-invite");
                        let dpad_focused = state.focus.is_focused_visible(input_id);
                        let out = form_text_input_with_layouter(
                            ui,
                            "join-modal-invite",
                            &mut state.input,
                            FormTextInputOptions::default()
                                .with_placeholder("Room code or invite link")
                                .with_width(input_w)
                                .with_mono(true)
                                .with_char_limit(MAX_INVITE_BYTES + 16)
                                .with_dpad_focused(dpad_focused),
                            &mut invite_layout_mono,
                            Some(&mut zone),
                        );
                        if out.submitted {
                            enter_pressed = true;
                        }
                        let check_enabled = !state.input.trim().is_empty();
                        let check_btn = ui
                            .add_enabled_ui(check_enabled, |ui| form_secondary_button(ui, "Check"))
                            .inner;
                        zone.register_enabled(check_btn.id, check_enabled);
                        if check_btn.clicked() && check_enabled {
                            let raw = state.input.trim().to_owned();
                            state.last_preflight_input = raw.clone();
                            commands.push(CouchCommand::RunInvitePreflight { code: raw });
                        }
                    });

                    // Live security-checked parse preview.
                    preview = parse_preview(&state.input, default_relay);
                    if let PreviewResult::Valid(_) = &preview {
                        let trimmed = state.input.trim();
                        if state.last_preflight_input != trimmed {
                            state.last_preflight_input = trimmed.to_owned();
                            commands.push(CouchCommand::RunInvitePreflight {
                                code: trimmed.to_owned(),
                            });
                        }
                    }

                    draw_parse_status_line(ui, &preview);

                    // Mandatory amber Custom Relay confirmation gate.
                    let custom_relay_host: Option<String> = snapshot
                        .custom_relay_confirmation
                        .map(str::to_owned)
                        .or_else(|| match &preview {
                            PreviewResult::Valid(p) if p.is_custom_relay => p.relay_host.clone(),
                            _ => None,
                        });

                    custom_relay_unconfirmed = match custom_relay_host.as_deref() {
                        Some(host) => state.confirmed_custom_relay.as_deref() != Some(host),
                        None => false,
                    };

                    if let Some(host) = custom_relay_host.as_deref() {
                        draw_custom_relay_gate(
                            ui,
                            host,
                            !custom_relay_unconfirmed,
                            &mut zone,
                            state,
                            commands,
                        );
                    }

                    if let Some(error) = snapshot.error {
                        ui.colored_label(ALERT, error);
                    }
                    if let Some(preflight) = &snapshot.invite_preflight {
                        draw_preflight_summary(ui, preflight, &mut zone, commands);
                    }

                    // Open Rooms quick list.
                    if let Some(status) = snapshot.open_rooms_status {
                        ui.label(RichText::new(status).color(TEXT_MUTED));
                    } else {
                        draw_open_rooms_section(
                            ui,
                            snapshot.open_rooms,
                            state,
                            &mut zone,
                            commands,
                        );
                    }
                    ui.add_space(4.0);
                });

            // Pinned footer outside ScrollArea so primary CTAs never scroll off-screen.
            let parsed_code = match &preview {
                PreviewResult::Valid(p) => Some(p.code.as_str()),
                _ => None,
            };
            let preflight_blocks = snapshot
                .invite_preflight
                .as_ref()
                .is_some_and(|p| p.busy || !p.ready_to_join);
            let can_connect =
                parsed_code.is_some() && !preflight_blocks && !custom_relay_unconfirmed;

            let mut footer_ui = child_at(ui, footer_rect);
            footer_ui.spacing_mut().item_spacing.y = 0.0;
            hline(&footer_ui, modal_rect, footer_rect.top());
            footer_ui.add_space(10.0);
            footer_ui.horizontal(|ui| {
                let cancel_btn = form_secondary_button(ui, "Cancel");
                zone.register(cancel_btn.id);
                if cancel_btn.clicked() {
                    commands.push(CouchCommand::CloseJoinModal);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let join_btn = ui
                        .add_enabled_ui(can_connect, |ui| form_primary_button(ui, "Join Room"))
                        .inner;
                    zone.register_enabled(join_btn.id, can_connect);

                    let spectate_btn = ui
                        .add_enabled_ui(can_connect, |ui| {
                            form_secondary_button(ui, "Watch as Spectator")
                        })
                        .inner;
                    zone.register_enabled(spectate_btn.id, can_connect);

                    if can_connect && (join_btn.clicked() || enter_pressed) {
                        state.spectator_requested = false;
                        emit_join_command(snapshot, state, commands);
                    } else if can_connect && spectate_btn.clicked() {
                        state.spectator_requested = true;
                        emit_join_command(snapshot, state, commands);
                        commands.push(CouchCommand::RequestSeat { seat: None });
                    }
                });
            });
        });

    state.focus.register_zone(zone);
    state.focus.ensure_valid_focus();
    true
}

fn emit_join_command(
    snapshot: &CouchHomeSnapshot<'_>,
    state: &JoinModalState,
    commands: &mut Vec<CouchCommand>,
) {
    let raw = state.input.trim();
    if let Some(preflight) = &snapshot.invite_preflight {
        let same_room = matches!(parse_preview(raw, snapshot.relay_url), PreviewResult::Valid(p) if p.code == preflight.invite_code);
        if same_room && preflight.ready_to_join && !preflight.busy {
            commands.push(CouchCommand::ConfirmJoinAfterPreflight {
                code: preflight.invite_code.to_owned(),
            });
            return;
        }
    }
    if !raw.is_empty() {
        commands.push(CouchCommand::JoinRoom {
            code: raw.to_owned(),
        });
    }
}

fn draw_parse_status_line(ui: &mut Ui, preview: &PreviewResult) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        match preview {
            PreviewResult::Empty => {}
            PreviewResult::Valid(parsed) => {
                status_dot(ui, READY);
                ui.label(
                    RichText::new(format!("Room {}", parsed.code))
                        .font(mono_medium(12.0))
                        .color(READY),
                );
                if parsed.privacy == InvitePrivacy::EndToEnd {
                    egui::Frame::new()
                        .fill(READY.gamma_multiply(0.12))
                        .stroke(Stroke::new(1.0, READY.gamma_multiply(0.5)))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("End-to-End Encrypted")
                                    .font(ui_semibold(11.0))
                                    .color(READY),
                            );
                        });
                }
                let note = match parsed.privacy {
                    InvitePrivacy::EndToEnd => "Private link",
                    InvitePrivacy::AccessKey => "Access key included",
                    InvitePrivacy::Open => "Open room",
                };
                ui.label(
                    RichText::new(note)
                        .font(ui_regular(11.5))
                        .color(TEXT_SECONDARY),
                );
            }
            PreviewResult::TooLong => {
                status_dot(ui, ALERT);
                ui.label(
                    RichText::new("This invite is too long. Try the room code instead.")
                        .font(ui_medium(12.0))
                        .color(ALERT),
                );
            }
            PreviewResult::QueryKeyRejected => {
                status_dot(ui, ALERT);
                ui.label(
                    RichText::new(
                        "This link exposes a private key. Ask the host to copy a new invite.",
                    )
                    .font(ui_medium(12.0))
                    .color(ALERT),
                );
            }
            PreviewResult::UnsafeRelay => {
                status_dot(ui, ALERT);
                ui.label(
                    RichText::new(
                        "This server address isn’t safe to use. Ask the host for a new invite.",
                    )
                    .font(ui_medium(12.0))
                    .color(ALERT),
                );
            }
            PreviewResult::Unrecognized => {
                status_dot(ui, BUILDING);
                ui.label(
                    RichText::new("Check your room code or paste a complete invite link.")
                        .font(ui_regular(12.0))
                        .color(TEXT_MUTED),
                );
            }
        }
    });
}

fn draw_custom_relay_gate(
    ui: &mut Ui,
    host: &str,
    confirmed: bool,
    zone: &mut FocusZone,
    state: &mut JoinModalState,
    commands: &mut Vec<CouchCommand>,
) {
    let border = if confirmed {
        READY.gamma_multiply(0.75)
    } else {
        BUILDING
    };
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.2, border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.horizontal(|ui| {
                status_dot(ui, if confirmed { READY } else { BUILDING });
                let title = if confirmed {
                    "Custom Relay Confirmed"
                } else {
                    "Custom Relay"
                };
                ui.label(
                    RichText::new(title)
                        .font(ui_semibold(13.0))
                        .color(if confirmed { READY } else { BUILDING }),
                );
                ui.label(RichText::new(host).font(mono_medium(12.0)).color(TEXT));
            });
            ui.label(
                RichText::new(
                    "This invite connects outside the default relay (wss://relay.fn64.app). Confirm only if you trust the operator running this host.",
                )
                .font(ui_regular(12.0))
                .color(TEXT_SECONDARY),
            );
            if !confirmed {
                let confirm_btn = ui.add(
                    egui::Button::new(
                        RichText::new("Confirm Custom Relay")
                            .font(ui_semibold(12.5))
                            .color(CANVAS),
                    )
                    .fill(BUILDING)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(8)),
                );
                paint_focus_ring(ui, &confirm_btn);
                zone.register(confirm_btn.id);
                if confirm_btn.clicked() {
                    state.confirmed_custom_relay = Some(host.to_owned());
                    commands.push(CouchCommand::ConfirmCustomRelay(host.to_owned()));
                }
            }
        });
}

fn draw_preflight_summary(
    ui: &mut Ui,
    preflight: &InvitePreflightUi<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    if preflight.busy {
        ui.label("Checking your invite…");
        return;
    }
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(12)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            for check in preflight.checks {
                let color = match check.status {
                    PreflightCheckStatus::Pass => READY,
                    PreflightCheckStatus::Pending => TEXT_MUTED,
                    PreflightCheckStatus::Warning => BUILDING,
                    PreflightCheckStatus::Fail => ALERT,
                };
                ui.horizontal_top(|ui| {
                    status_dot(ui, color);
                    ui.add_sized(
                        Vec2::new(98.0, 18.0),
                        egui::Label::new(
                            RichText::new(check.kind.label())
                                .font(ui_medium(12.5))
                                .color(TEXT),
                        ),
                    );
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(check.summary)
                                .font(ui_regular(12.5))
                                .color(TEXT_SECONDARY),
                        );
                        if let Some(remedy) = check.remedy {
                            ui.label(RichText::new(remedy).font(ui_medium(12.0)).color(color));
                        }
                        if check.kind == PreflightCheckKind::LocalRom
                            && check.status == PreflightCheckStatus::Fail
                        {
                            ui.horizontal_wrapped(|ui| {
                                let locate = form_secondary_button(ui, "Locate Game...");
                                zone.register(locate.id);
                                if locate.clicked() {
                                    commands.push(CouchCommand::OpenRomDialog);
                                }
                                let folder = form_secondary_button(ui, "Add Folder...");
                                zone.register(folder.id);
                                if folder.clicked() {
                                    commands.push(CouchCommand::AddLibraryFolder);
                                }
                            });
                        }
                    });
                });
            }
            if preflight.ready_to_join {
                ui.label(
                    RichText::new("Next, review the host's cheat policy before joining.")
                        .font(ui_medium(12.5))
                        .color(TEXT_SECONDARY),
                );
            }
            if !preflight.host_save_disclosure.is_empty()
                && !preflight
                    .checks
                    .iter()
                    .any(|check| check.summary == preflight.host_save_disclosure)
            {
                ui.label(preflight.host_save_disclosure);
            }
        });
}

fn draw_open_rooms_section(
    ui: &mut Ui,
    rooms: &[OpenRoomItem<'_>],
    state: &mut JoinModalState,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    ui.add_space(2.0);
    let matching = rooms.iter().filter(|r| r.library_match).count();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("OR JOIN AN OPEN ROOM")
                .font(mono_medium(11.0))
                .color(TEXT_MUTED),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let count_text = if rooms.is_empty() {
                "0 open rooms".to_owned()
            } else {
                format!("{matching} matching your library")
            };
            ui.label(
                RichText::new(count_text)
                    .font(ui_regular(11.5))
                    .color(TEXT_MUTED),
            );
        });
    });

    if rooms.is_empty() {
        ui.label(
            RichText::new("No public open rooms right now — paste an invite link above or host from Library.")
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
        );
        return;
    }

    for room in rooms {
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(room.game_title)
                                    .font(ui_semibold(13.0))
                                    .color(TEXT),
                            );
                            ui.label(
                                RichText::new(format!("Host: {}", room.host_name))
                                    .font(ui_regular(12.0))
                                    .color(TEXT_MUTED),
                            );
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let (match_text, match_color) = if room.library_match {
                                ("ROM Match", READY)
                            } else {
                                ("Missing ROM", BUILDING)
                            };
                            status_dot(ui, match_color);
                            ui.label(
                                RichText::new(match_text)
                                    .font(ui_medium(11.5))
                                    .color(match_color),
                            );
                            let mut meta =
                                format!("{} / {} seats", room.seated_count, room.max_seats);
                            if let Some(ping) = room.ping_ms {
                                meta.push_str(&format!(" / {ping} ms"));
                            }
                            if let Some(region) = room.region {
                                meta.push_str(&format!(" / {region}"));
                            }
                            ui.label(
                                RichText::new(meta)
                                    .font(mono_medium(11.0))
                                    .color(TEXT_MUTED),
                            );
                        });
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = ui.add(
                            egui::Button::new(
                                RichText::new("Join").font(ui_medium(12.5)).color(TEXT),
                            )
                            .fill(RAISED)
                            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                            .corner_radius(CornerRadius::same(8)),
                        );
                        paint_focus_ring(ui, &btn);
                        zone.register(btn.id);
                        if btn.clicked() {
                            state.input = room.code.to_owned();
                            state.last_preflight_input = state.input.clone();
                            commands.push(CouchCommand::JoinRoom {
                                code: room.code.to_owned(),
                            });
                        }
                    });
                });
            });
    }
}

/// Pure UI-side preview parser enforcing the exact same 6 security rules as
/// `fn64_net::room::Invite::parse` (512B cap, strict RFC 3986 percent-decoding,
/// key validation, `#key=` fragment privacy, `wss://`/loopback `ws://` allowlist,
/// and zero bare-word prose scraping).
pub(super) fn parse_preview(raw: &str, default_relay_url: &str) -> PreviewResult {
    if raw.len() > MAX_INVITE_BYTES {
        return PreviewResult::TooLong;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return PreviewResult::Empty;
    }
    if trimmed.len() == 6 && trimmed.is_ascii() {
        let upper = trimmed.to_ascii_uppercase();
        if is_valid_room_code(&upper) {
            return PreviewResult::Valid(ParsedPreview {
                code: upper,
                privacy: InvitePrivacy::Open,
                relay_host: None,
                is_custom_relay: false,
            });
        }
    }

    let token = if !trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        match_url_prefix(trimmed)
    } else {
        extract_prose_url(trimmed)
    };
    let Some((legacy_room, rest)) = token else {
        return PreviewResult::Unrecognized;
    };

    if rest.is_empty()
        || rest
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b < 0x20 || b == 0x7F)
    {
        return PreviewResult::Unrecognized;
    }

    let (before_frag, frag) = match rest.split_once('#') {
        Some((before, f)) => (before, Some(f)),
        None => (rest, None),
    };
    if frag.is_some_and(|f| f.contains('#')) {
        return PreviewResult::Unrecognized;
    }
    let (code_raw, query) = match before_frag.split_once('?') {
        Some((c, q)) => (c, Some(q)),
        None => (before_frag, None),
    };
    if code_raw.contains('/') {
        return PreviewResult::Unrecognized;
    }
    let Some(decoded_code) = percent_decode_strict(code_raw) else {
        return PreviewResult::Unrecognized;
    };
    if !decoded_code.is_ascii() {
        return PreviewResult::Unrecognized;
    }
    let code = decoded_code.to_ascii_uppercase();
    if !is_valid_room_code(&code) {
        return PreviewResult::Unrecognized;
    }

    let mut has_key = false;
    let mut relay_url: Option<String> = None;

    if let Some(q) = query {
        for pair in q.split('&') {
            if pair.is_empty() {
                return PreviewResult::Unrecognized;
            }
            let Some((k, v)) = pair.split_once('=') else {
                return PreviewResult::Unrecognized;
            };
            let (Some(name), Some(val)) = (percent_decode_strict(k), percent_decode_strict(v))
            else {
                return PreviewResult::Unrecognized;
            };
            if name.eq_ignore_ascii_case("psk") {
                return PreviewResult::QueryKeyRejected;
            }
            if name.eq_ignore_ascii_case("key") {
                if !legacy_room {
                    return PreviewResult::QueryKeyRejected;
                }
                if has_key || !is_valid_join_key(&val) {
                    return PreviewResult::Unrecognized;
                }
                has_key = true;
            } else if name.eq_ignore_ascii_case("relay") {
                if relay_url.is_some() {
                    return PreviewResult::Unrecognized;
                }
                let Some(valid) = parse_relay_host(&val) else {
                    return PreviewResult::UnsafeRelay;
                };
                relay_url = Some(valid.0);
            }
        }
    }

    // Modern #key grants relay access. Only #psk (legacy room links: #key)
    // supplies the end-to-end secret in fn64_net::room::Invite.
    let mut has_psk = false;
    if let Some(f) = frag {
        for pair in f.split('&') {
            if pair.is_empty() {
                return PreviewResult::Unrecognized;
            }
            let Some((k, v)) = pair.split_once('=') else {
                return PreviewResult::Unrecognized;
            };
            let (Some(name), Some(val)) = (percent_decode_strict(k), percent_decode_strict(v))
            else {
                return PreviewResult::Unrecognized;
            };
            if (!legacy_room && name.eq_ignore_ascii_case("psk")) || (legacy_room && name == "key")
            {
                if has_psk || val.len() != 64 || !val.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return PreviewResult::Unrecognized;
                }
                has_psk = true;
            } else if legacy_room {
                return PreviewResult::Unrecognized;
            } else if name.eq_ignore_ascii_case("key") {
                if has_key || !is_valid_join_key(&val) {
                    return PreviewResult::Unrecognized;
                }
                has_key = true;
            } else if name.eq_ignore_ascii_case("relay") {
                if relay_url.is_some() {
                    return PreviewResult::Unrecognized;
                }
                let Some(valid) = parse_relay_host(&val) else {
                    return PreviewResult::UnsafeRelay;
                };
                relay_url = Some(valid.0);
            }
        }
    }

    let (relay_host, is_custom_relay) = match relay_url.as_deref() {
        None => (None, false),
        Some(url) => {
            let parsed = parse_relay_host(url);
            let default = parse_relay_host(default_relay_url);
            match (parsed, default) {
                (Some((_, host, scheme_wss, eff_port)), Some((_, dhost, d_wss, d_port))) => {
                    let custom =
                        scheme_wss != d_wss || host != dhost || eff_port != d_port;
                    (Some(host), custom)
                }
                (Some((_, host, _, _)), None) => (Some(host), true),
                _ => return PreviewResult::UnsafeRelay,
            }
        }
    };

    PreviewResult::Valid(ParsedPreview {
        code,
        privacy: if has_psk {
            InvitePrivacy::EndToEnd
        } else if has_key {
            InvitePrivacy::AccessKey
        } else {
            InvitePrivacy::Open
        },
        relay_host,
        is_custom_relay,
    })
}

fn is_valid_room_code(code: &str) -> bool {
    code.len() == 6
        && code
            .bytes()
            .all(|b| matches!(b, b'2'..=b'9' | b'A'..=b'H' | b'J'..=b'N' | b'P'..=b'Z'))
}

fn is_valid_join_key(key: &str) -> bool {
    (4..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn match_url_prefix(s: &str) -> Option<(bool, &str)> {
    for (prefix, legacy) in [
        (WEB_JOIN_PREFIX, false),
        (NATIVE_JOIN_PREFIX, false),
        (LEGACY_ROOM_PREFIX, true),
    ] {
        if let Some(head) = s.get(..prefix.len()) {
            if head.eq_ignore_ascii_case(prefix) {
                return Some((legacy, &s[prefix.len()..]));
            }
        }
    }
    None
}

fn extract_prose_url(text: &str) -> Option<(bool, &str)> {
    let bytes = text.as_bytes();
    for (idx, _) in text.char_indices() {
        if idx > 0 {
            let prev = bytes[idx - 1];
            if !prev.is_ascii_whitespace()
                && !matches!(prev, b'<' | b'(' | b'[' | b'"' | b'\'' | b':')
            {
                continue;
            }
        }
        let slice = &text[idx..];
        if let Some((legacy, _)) = match_url_prefix(slice) {
            let end = slice
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(slice.len());
            let token = slice[..end].trim_end_matches(|c: char| {
                matches!(c, '.' | ',' | '!' | ';' | ')' | ']' | '>' | '"' | '\'')
            });
            if let Some((_, rest)) = match_url_prefix(token) {
                return Some((legacy, rest));
            }
        }
    }
    None
}

fn percent_decode_strict(input: &str) -> Option<String> {
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == 0x7F {
            return None;
        }
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let decoded = (hex(bytes[i + 1])? << 4) | hex(bytes[i + 2])?;
            if decoded < 0x20 || decoded == 0x7F {
                return None;
            }
            out.push(decoded);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Returns `(raw_url, host_display, is_wss, effective_port)`.
fn parse_relay_host(raw: &str) -> Option<(String, String, bool, u16)> {
    if raw.is_empty()
        || raw.len() > MAX_INVITE_BYTES
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b < 0x20 || b == 0x7F || b == b'#' || b == b'\\')
    {
        return None;
    }
    let (is_wss, rest) = if raw
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("wss://"))
    {
        (true, &raw[6..])
    } else if raw
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("ws://"))
    {
        (false, &raw[5..])
    } else {
        return None;
    };
    let auth_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host_lower, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']')?;
        let inner = &after_open[..close];
        if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return None;
        }
        let trailing = &after_open[close + 1..];
        let port = if trailing.is_empty() {
            None
        } else {
            let p = trailing.strip_prefix(':')?;
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let num: u16 = p.parse().ok()?;
            (num > 0).then_some(num)?
                .into()
        };
        (format!("[{}]", inner.to_ascii_lowercase()), port)
    } else {
        let (host, port_part) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if host.is_empty()
            || host.starts_with('.')
            || host.ends_with('.')
            || host.contains("..")
            || !host.split('.').all(|l| {
                !l.is_empty()
                    && !l.starts_with('-')
                    && !l.ends_with('-')
                    && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return None;
        }
        let port = match port_part {
            Some(p) => {
                if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let num: u16 = p.parse().ok()?;
                if num == 0 {
                    return None;
                }
                Some(num)
            }
            None => None,
        };
        (host.to_ascii_lowercase(), port)
    };
    if !is_wss && !matches!(host_lower.as_str(), "127.0.0.1" | "[::1]" | "localhost") {
        return None;
    }
    let eff_port = port.unwrap_or(if is_wss { 443 } else { 80 });
    let display = match port {
        Some(p) => format!("{host_lower}:{p}"),
        None => host_lower,
    };
    Some((raw.to_owned(), display, is_wss, eff_port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::couch::model::{InputGlyphSet, PreflightCheckRow};
    use crate::couch::theme::apply_couch_theme;
    use egui::Pos2;

    fn run_modal(
        ctx: &egui::Context,
        snap: &CouchHomeSnapshot<'_>,
        state: &mut JoinModalState,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Vec<CouchCommand>, bool) {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
            events,
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(1.0);
        let mut commands = Vec::new();
        let mut painted = false;
        let mut out = ctx.run_ui(raw, |ui| {
            painted = draw(ui, snap, state, &mut commands);
        });
        out.textures_delta.clear();
        (out, commands, painted)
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
    fn invite_mask_covers_mixed_case_encoded_and_rejected_query_parameters() {
        for (raw, masked) in [
            ("ABC234", "ABC234"),
            ("?key=ab&psk=cd", "?key=••&psk=••"),
            ("#PSK=123&%6Bey=é", "#PSK=•••&%6Bey=•"),
            ("?pSk=1#key=2&relay=host", "?pSk=•#key=•&relay=host"),
            ("#psk=é%3D🌐%3Brelay=x", "#psk=•••••%3Brelay=x"),
            ("#key=é%26psk%3d秘密;relay=x", "#key=•%26psk%3d••;relay=x"),
            (
                "Join fn64://join/ABC234#key=a=b now",
                "Join fn64://join/ABC234#key=••• now",
            ),
        ] {
            let display = masked_invite(raw);
            assert_eq!(display.chars().count(), raw.chars().count());
            assert_eq!(display, masked);
        }

        for raw in [
            "https://fn64.app/join/ABC234%23key=SECRET",
            "https://fn64.app/join/ABC234%3Fkey=SECRET",
            "https://fn64.app/join/ABC234#psk%3DSECRET",
            "https://fn64.app/join/ABC234%23psk%3DSECRET",
            "https://fn64.app/join/ABC234#relay=wss%3A%2F%2Fx%26psk=SECRET",
            "https://l.example/l.php?u=https%3A%2F%2Ffn64.app%2Fjoin%2FABC234%23psk%3DSECRET",
            "#key =SECRET",
            "#key =  SECRET",
            "%23psk%20%3DSECRET",
            "?relay=x; psk\t=SECRET",
            "?relay=x%3b%6Bey%3dSECRET",
            "%3fkey%3DSECRET",
        ] {
            let masked = masked_invite(raw);
            assert_eq!(masked.chars().count(), raw.chars().count());
            let prefix = raw.strip_suffix("SECRET").unwrap();
            assert_eq!(masked, format!("{prefix}••••••"));
        }
    }

    #[test]
    fn encryption_badge_follows_the_invite_secret_not_the_relay_access_key() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let secret = "ab".repeat(32);
        for (input, encrypted) in [
            (format!("fn64://room/ABC234#key={secret}"), true),
            (format!("https://fn64.app/join/ABC234#psk={secret}"), true),
            (format!("fn64://join/ABC234#key=access&psk={secret}"), true),
            ("fn64://join/ABC234#key=access".into(), false),
            ("fn64://join/ABC234#psk=short".into(), false),
            ("ABC234".into(), false),
        ] {
            let preview = parse_preview(&input, PRODUCTION_RELAY_URL);
            let mut out = ctx.run_ui(Default::default(), |ui| {
                draw_parse_status_line(ui, &preview)
            });
            out.textures_delta.clear();
            assert_eq!(
                find_label(&out, "End-to-End Encrypted").is_some(),
                encrypted
            );
            if encrypted {
                assert!(find_label(&out, "Private link").is_some());
            }
        }
    }

    #[test]
    fn custom_relay_gate_blocks_join_until_explicit_amber_confirmation() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut state = JoinModalState {
            input: "fn64://join/K7M4P2#key=9f2a&relay=wss%3A%2F%2Fcustom.example.com".into(),
            ..JoinModalState::default()
        };
        let snap = CouchHomeSnapshot {
            join_modal_open: true,
            relay_url: PRODUCTION_RELAY_URL,
            glyph_set: InputGlyphSet::KeyboardMouse,
            ..CouchHomeSnapshot::default()
        };

        let _ = run_modal(&ctx, &snap, &mut state, Vec::new());
        let (out, _, painted) = run_modal(&ctx, &snap, &mut state, Vec::new());
        assert!(painted);
        assert!(find_label(&out, "Custom Relay").is_some());
        assert!(find_label(&out, "custom.example.com").is_some());
        assert!(find_label(&out, "Confirm Custom Relay").is_some());

        // Clicking Join Room before confirming custom relay emits nothing!
        let join_pos = find_label(&out, "Join Room").unwrap();
        let (_, cmds, _) = run_modal(&ctx, &snap, &mut state, click_events(join_pos));
        assert!(
            cmds.is_empty(),
            "Join Room must stay locked until custom relay is explicitly confirmed"
        );

        // Clicking Confirm Custom Relay emits ConfirmCustomRelay and unlocks Join Room.
        let confirm_pos = find_label(&out, "Confirm Custom Relay").unwrap();
        let (_, cmds, _) = run_modal(&ctx, &snap, &mut state, click_events(confirm_pos));
        assert_eq!(
            cmds,
            [CouchCommand::ConfirmCustomRelay(
                "custom.example.com".into()
            )]
        );

        let (out2, _, _) = run_modal(&ctx, &snap, &mut state, Vec::new());
        let join_pos2 = find_label(&out2, "Join Room").unwrap();
        let (_, cmds, _) = run_modal(&ctx, &snap, &mut state, click_events(join_pos2));
        assert_eq!(
            cmds,
            [CouchCommand::JoinRoom {
                code: "fn64://join/K7M4P2#key=9f2a&relay=wss%3A%2F%2Fcustom.example.com".into(),
            }]
        );
    }

    #[test]
    fn join_modal_rejects_query_key_shows_rom_mismatch_and_lists_open_rooms() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut state = JoinModalState {
            input: "https://fn64.app/join/K7M4P2?key=9f2a".into(),
            ..JoinModalState::default()
        };
        let open_rooms = [OpenRoomItem {
            code: "M8N9P2",
            game_title: "Starlight Harbor",
            host_name: "Marcus",
            seated_count: 2,
            max_seats: 4,
            ping_ms: Some(31),
            region: Some("US-East"),
            library_match: true,
            ..Default::default()
        }];
        let checks = [PreflightCheckRow {
            kind: PreflightCheckKind::LocalRom,
            status: PreflightCheckStatus::Fail,
            summary: "Different revision of Alpenglow GP in local library.",
            remedy: Some("Add the matching ROM revision to your Library."),
        }];
        let snap = CouchHomeSnapshot {
            join_modal_open: true,
            open_rooms: &open_rooms,
            invite_preflight: Some(InvitePreflightUi {
                invite_code: "K7M4P2",
                relay_url: PRODUCTION_RELAY_URL,
                busy: false,
                ready_to_join: false,
                host_save_disclosure: "Host save shared; your saves stay untouched.",
                checks: &checks,
            }),
            ..CouchHomeSnapshot::default()
        };

        let _ = run_modal(&ctx, &snap, &mut state, Vec::new());
        let (out, _, _) = run_modal(&ctx, &snap, &mut state, Vec::new());
        assert!(find_label(
            &out,
            "This link exposes a private key. Ask the host to copy a new invite."
        )
        .is_some());
        assert!(find_label(&out, "Your game").is_some());
        assert!(find_label(&out, "Locate Game...").is_some());
        assert!(find_label(&out, "Add the matching ROM revision to your Library.").is_some());
        assert!(find_label(&out, "2 / 4 seats / 31 ms / US-East").is_some());
        assert!(find_label(&out, "Starlight Harbor").is_some());

        // Clicking Locate Game... emits OpenRomDialog.
        let locate_pos = find_label(&out, "Locate Game...").unwrap();
        let (_, locate_cmds, _) = run_modal(&ctx, &snap, &mut state, click_events(locate_pos));
        assert_eq!(locate_cmds, [CouchCommand::OpenRomDialog]);

        // Focus zone registered with TextEdit and enabled controls.
        assert_eq!(state.focus_graph().zones().len(), 1);
        assert_eq!(state.focus_graph().zones()[0].id(), FocusZoneId::JOIN_MODAL);
        assert!(state.focus_graph().zones()[0]
            .controls()
            .iter()
            .any(|c| c.is_text_edit));

        // Clicking Join on an open room emits JoinRoom with that room's code.
        let join_open = find_label(&out, "Join").unwrap();
        let (_, cmds, _) = run_modal(&ctx, &snap, &mut state, click_events(join_open));
        assert_eq!(
            cmds,
            [CouchCommand::JoinRoom {
                code: "M8N9P2".into(),
            }]
        );
    }

    #[test]
    fn preview_parser_enforces_prose_non_matching_duplicate_keys_and_512b_cap() {
        assert_eq!(
            parse_preview("thanks!", PRODUCTION_RELAY_URL),
            PreviewResult::Unrecognized
        );
        assert_eq!(
            parse_preview(&"A".repeat(513), PRODUCTION_RELAY_URL),
            PreviewResult::TooLong
        );
        assert_eq!(
            parse_preview(
                "fn64://join/K7M4P2#relay=ws%3A%2F%2Fevil.example%3A8787",
                PRODUCTION_RELAY_URL
            ),
            PreviewResult::UnsafeRelay
        );
        // Reject duplicate query+fragment key identically to fn64-net::Invite::parse.
        assert_eq!(
            parse_preview(
                "fn64://room/K7M4P2?key=good1#key=good2",
                PRODUCTION_RELAY_URL
            ),
            PreviewResult::Unrecognized
        );
        assert_eq!(
            parse_preview(
                "fn64://room/K7M4P2?key=good1&key=good2",
                PRODUCTION_RELAY_URL
            ),
            PreviewResult::Unrecognized
        );
    }

    #[test]
    fn modal_foreground_backdrop_absorbs_clicks_without_lifting_over_modal_card() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut state = JoinModalState::default();
        let snap = CouchHomeSnapshot {
            join_modal_open: true,
            relay_url: PRODUCTION_RELAY_URL,
            glyph_set: InputGlyphSet::KeyboardMouse,
            ..CouchHomeSnapshot::default()
        };

        let run_with_bg = |events: Vec<egui::Event>, state: &mut JoinModalState| {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
                events,
                ..Default::default()
            };
            raw.viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .native_pixels_per_point = Some(1.0);
            let mut bg_clicked = false;
            let mut commands = Vec::new();
            let mut out = ctx.run_ui(raw, |ui| {
                // Underlying button sitting near top-left outside the centered modal card.
                if ui.button("Underlying Play").clicked() {
                    bg_clicked = true;
                }
                let _ = draw(ui, &snap, state, &mut commands);
            });
            out.textures_delta.clear();
            (out, bg_clicked, commands)
        };

        let _ = run_with_bg(Vec::new(), &mut state);
        let (out, _, _) = run_with_bg(Vec::new(), &mut state);
        let bg_pos = find_label(&out, "Underlying Play").expect("underlying button painted");
        let cancel_pos = find_label(&out, "Cancel").expect("modal Cancel button painted");

        // 1. Click on the dim backdrop outside the modal card first:
        //    underlying Home button must NOT fire.
        let (_, bg_clicked, cmds) = run_with_bg(click_events(bg_pos), &mut state);
        assert!(
            !bg_clicked && cmds.is_empty(),
            "foreground modal scrim must absorb clicks outside modal without hitting controls underneath"
        );

        // 2. Immediately click Cancel inside the modal card:
        //    scrim click must NOT have elevated above the modal card!
        let (_, bg_clicked_after, cancel_cmds) =
            run_with_bg(click_events(cancel_pos), &mut state);
        assert!(!bg_clicked_after);
        assert_eq!(
            cancel_cmds,
            [CouchCommand::CloseJoinModal],
            "clicking the dim backdrop must never trap or obscure modal card controls"
        );
    }
}

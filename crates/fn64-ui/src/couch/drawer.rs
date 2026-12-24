//! The docked in-game "Couch Drawer".

use egui::{CornerRadius, Rect, RichText, Sense, Stroke, Ui, Vec2};

use super::model::{
    CouchCommand, DrawerTab, EngineMode, ExportStatus, GameAspect, GameSnapshot,
    InternalResolution, NativeStatus, PortOccupant, RoomPhase, ViewFilter,
};
use super::room::{chat_composer, chat_lines, link_indicator, notice_card};
use super::save_cards::{draw_saves_tab, SaveCardsState};
use super::theme::{ALERT, CANVAS, EMERALD, HAIRLINE, TEXT_MUTED};
use super::widgets::{
    automatic_native_switch, card_frame, child_at, drop_zone, hline, native_status, port_badge, port_status, primary_button,
    segmented, tab, COMPILE_NATIVE,
};

const CHAT_MIN_HEIGHT: f32 = 96.0;

#[derive(Debug, Default)]
pub(super) struct DrawerState {
    pub tab: DrawerTab,
    pub chat_input: String,
    pub save_cards: SaveCardsState,
}

/// Draw into `rect` and report whether the push-to-talk button is held.
pub(super) fn draw_drawer(
    ui: &mut Ui,
    rect: Rect,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    hovering_file: bool,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    ui.painter().rect_filled(rect, CornerRadius::ZERO, CANVAS);
    ui.painter().vline(
        rect.left() + 0.5,
        rect.y_range(),
        Stroke::new(1.0, HAIRLINE),
    );
    let inner = rect.shrink2(Vec2::new(12.0, 10.0));
    let mut drawer = child_at(ui, inner);
    let ui = &mut drawer;
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().button_padding.x = 4.0;
        ui.spacing_mut().item_spacing.x = 10.0;
        for (value, label) in [
            (DrawerTab::Couch, "Couch"),
            (DrawerTab::Saves, "Saves"),
            (DrawerTab::VisualsAndMods, "Visuals & Mods"),
            (DrawerTab::Export, "Export"),
        ] {
            if tab(ui, label, state.tab == value) {
                state.tab = value;
            }
        }
    });
    ui.add_space(4.0);
    hline(ui, rect, ui.cursor().top());
    ui.add_space(6.0);

    match state.tab {
        DrawerTab::Couch => draw_couch_tab(ui, snapshot, state, commands),
        DrawerTab::Saves => {
            scroll(ui, "fn64-drawer-saves", |ui| {
                draw_saves_tab(
                    ui,
                    snapshot.save_states.as_ref(),
                    &mut state.save_cards,
                    commands,
                );
            });
            false
        }
        DrawerTab::VisualsAndMods => {
            scroll(ui, "fn64-drawer-visuals", |ui| {
                draw_visuals_tab(ui, snapshot, hovering_file, commands);
            });
            false
        }
        DrawerTab::Export => {
            scroll(ui, "fn64-drawer-export", |ui| {
                draw_export_tab(ui, snapshot, commands);
            });
            false
        }
    }
}

fn scroll(ui: &mut Ui, id: &str, add: impl FnOnce(&mut Ui)) {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .show(ui, add);
}

fn draw_couch_tab(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    // Composer and telemetry stay pinned; players and chat share the rest.
    let footer_height = 84.0;
    let available = ui.available_rect_before_wrap();
    let split = (available.bottom() - footer_height).max(available.top());
    let upper = Rect::from_min_max(available.min, egui::pos2(available.right(), split));
    let lower = Rect::from_min_max(egui::pos2(available.left(), split), available.max);

    let mut ptt_held = false;
    let mut upper_ui = child_at(ui, upper);
    egui::ScrollArea::vertical()
        .id_salt("fn64-drawer-couch")
        .auto_shrink([false, false])
        .show(&mut upper_ui, |ui| {
            for (index, port) in snapshot.ports.iter().enumerate() {
                ui.horizontal(|ui| {
                    port_badge(ui, index, port);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        if port.occupant == PortOccupant::Empty {
                            ui.label(RichText::new("Open slot").color(TEXT_MUTED));
                            if ui.small_button("Invite").clicked() {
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
            if let Some(room) = &snapshot.room {
                let watching: Vec<&str> = room
                    .members
                    .iter()
                    .filter(|member| member.seat.is_none())
                    .map(|member| member.name)
                    .collect();
                if !watching.is_empty() {
                    let text = format!("Watching: {}", watching.join(", "));
                    ui.label(RichText::new(text).small().color(TEXT_MUTED));
                }
                if let Some(link) = room.link {
                    link_indicator(ui, link);
                }
                if let Some(notice) = room.notice {
                    notice_card(ui, notice);
                }
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let in_room = snapshot.room.is_some();
                let link = ui.add_enabled(in_room, egui::Button::new("Copy Room Link"));
                if link.clicked() {
                    commands.push(CouchCommand::CopyRoomLink);
                }
                let playing = |room: &super::model::RoomInfo<'_>| room.phase == RoomPhase::Playing;
                if let Some(room) = snapshot.room.as_ref().filter(|room| playing(room)) {
                    let label = if room.is_host { "End Match" } else { "Leave Match" };
                    if ui.button(label).clicked() {
                        commands.push(CouchCommand::EndMatch);
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                if ui.selectable_label(snapshot.muted, "Mute").clicked() {
                    commands.push(CouchCommand::SetMuted(!snapshot.muted));
                }
                if ui.selectable_label(snapshot.deafened, "Deafen").clicked() {
                    commands.push(CouchCommand::SetDeafened(!snapshot.deafened));
                }
                let ptt = ui.add_enabled(
                    snapshot.room.is_some() && !snapshot.muted,
                    egui::Button::new("PTT").sense(Sense::click_and_drag()),
                );
                ptt_held = ptt.is_pointer_button_down_on() && ptt.enabled();
            });
            ui.add_space(8.0);
            ui.label(
                RichText::new("ROOM CHAT")
                    .small()
                    .strong()
                    .color(TEXT_MUTED),
            );
            if snapshot.chat.is_empty() {
                let text = if snapshot.room.is_some() {
                    "No messages yet."
                } else {
                    "Join or host a room to chat."
                };
                ui.label(RichText::new(text).color(TEXT_MUTED));
            }
            // Chat scrolls on its own so new lines never push the players away.
            let height = ui.available_height().max(CHAT_MIN_HEIGHT);
            chat_lines(ui, "fn64-drawer-chat", snapshot.chat, height);
        });

    let mut lower_ui = child_at(ui, lower);
    let ui = &mut lower_ui;
    ui.add_space(6.0);
    let in_room = snapshot.room.is_some();
    chat_composer(ui, in_room, &mut state.chat_input, commands);
    telemetry_pill(ui, snapshot);
    ptt_held
}

fn telemetry_pill(ui: &mut Ui, snapshot: &GameSnapshot<'_>) {
    let fps = snapshot
        .fps
        .map_or_else(|| "-- fps".to_owned(), |fps| format!("{fps:.0} fps"));
    let text = format!(
        "{} · {fps} · {}",
        snapshot.save_chip.unwrap_or("no save"),
        snapshot.engine.label()
    );
    egui::Frame::new()
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(RichText::new(text).monospace().small().color(TEXT_MUTED));
        });
}

fn section(ui: &mut Ui, label: &str) {
    ui.add_space(8.0);
    ui.label(RichText::new(label).small().strong().color(TEXT_MUTED));
}

fn draw_visuals_tab(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    hovering_file: bool,
    commands: &mut Vec<CouchCommand>,
) {
    let visuals = snapshot.visuals;
    section(ui, "RESOLUTION");
    if let Some(value) = segmented(
        ui,
        visuals.resolution,
        &[
            (InternalResolution::Original, "Original"),
            (InternalResolution::Double, "2×"),
            (InternalResolution::Quadruple, "4×"),
        ],
    ) {
        commands.push(CouchCommand::SetResolution(value));
    }
    section(ui, "ASPECT");
    if let Some(value) = segmented(
        ui,
        visuals.aspect,
        &[
            (GameAspect::FourThree, "4:3"),
            (GameAspect::SixteenNine, "16:9"),
        ],
    ) {
        commands.push(CouchCommand::SetAspect(value));
    }
    section(ui, "FILTER");
    if let Some(value) = segmented(
        ui,
        visuals.filter,
        &[
            (ViewFilter::Clean, "Clean"),
            (ViewFilter::CrtScanlines, "CRT Scanlines"),
            (ViewFilter::N64Blur, "N64 Blur"),
        ],
    ) {
        commands.push(CouchCommand::SetFilter(value));
    }
    section(ui, "SYNC");
    let mut vsync = visuals.vsync;
    if ui.checkbox(&mut vsync, "V-Sync").changed() {
        commands.push(CouchCommand::SetVsync(vsync));
    }
    if let Some(target) = snapshot.frame_rate {
        ui.label(
            RichText::new(format!("Target: {target:?}"))
                .small()
                .color(TEXT_MUTED),
        );
    }

    section(ui, "HD TEXTURE PACKS");
    for pack in snapshot.texture_packs {
        let mut enabled = pack.enabled;
        if ui.checkbox(&mut enabled, pack.name).changed() {
            commands.push(CouchCommand::SetTexturePack {
                id: pack.id.to_owned(),
                enabled,
            });
        }
    }
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 76.0), Sense::hover());
    drop_zone(ui, rect, hovering_file);
    let mut content = child_at(ui, rect.shrink(10.0));
    content.vertical_centered(|ui| {
        ui.label(RichText::new("Drop a texture pack").color(TEXT_MUTED));
        if ui.button("Add Pack...").clicked() {
            commands.push(CouchCommand::AddTexturePackDialog);
        }
    });
}

fn draw_export_tab(ui: &mut Ui, snapshot: &GameSnapshot<'_>, commands: &mut Vec<CouchCommand>) {
    section(ui, "ENGINE MODE");
    let match_first = snapshot.in_match && snapshot.native == NativeStatus::Ready;
    ui.add_enabled_ui(!match_first, |ui| {
        if let Some(value) = segmented(
            ui,
            snapshot.engine,
            &[
                (EngineMode::InstantPlay, EngineMode::InstantPlay.label()),
                (
                    EngineMode::LocalNativeAot,
                    EngineMode::LocalNativeAot.label(),
                ),
            ],
        ) {
            commands.push(CouchCommand::SetEngineMode(value));
        }
    });
    if snapshot.engine == EngineMode::InstantPlay {
        native_status(ui, snapshot.native, true);
        let action = if match_first {
            ui.label(RichText::new("Leave the match to restart in native.").color(TEXT_MUTED));
            None
        } else if snapshot.native == NativeStatus::Ready {
            Some("Restart in Native")
        } else {
            snapshot.native.can_compile().then_some(COMPILE_NATIVE)
        };
        if let Some(label) = action {
            if ui.button(label).clicked() {
                commands.push(CouchCommand::SetEngineMode(EngineMode::LocalNativeAot));
            }
        }
    }
    automatic_native_switch(ui, snapshot.automatic_native, commands);
    ui.add_space(10.0);
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        let ready = matches!(
            snapshot.export,
            ExportStatus::Ready | ExportStatus::Done { .. } | ExportStatus::Failed { .. }
        );
        if ui
            .add_enabled_ui(ready, |ui| primary_button(ui, "Export Standalone App"))
            .inner
            .clicked()
        {
            commands.push(CouchCommand::ExportStandaloneApp);
        }
        let (text, color) = match snapshot.export {
            ExportStatus::Unavailable { reason } => (reason.to_owned(), TEXT_MUTED),
            ExportStatus::Ready => ("Ready to export.".to_owned(), TEXT_MUTED),
            ExportStatus::Running { step } => (format!("Exporting: {step}"), TEXT_MUTED),
            ExportStatus::Done { path } => (format!("Exported to {path}"), EMERALD),
            ExportStatus::Failed { message } => (format!("Export failed: {message}"), ALERT),
        };
        ui.label(RichText::new(text).color(color));
    });
}

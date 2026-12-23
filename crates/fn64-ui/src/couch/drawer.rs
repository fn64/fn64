//! The docked in-game "Couch Drawer".

use egui::{CornerRadius, Rect, RichText, Sense, Stroke, Ui, Vec2};

use super::model::{
    CouchCommand, DrawerTab, EngineMode, ExportStatus, GameAspect, GameSnapshot,
    InternalResolution, NativeStatus, PortOccupant, SaveStates, StateSlot, ViewFilter,
};
use super::theme::{ALERT, CANVAS, EMERALD, HAIRLINE, TEXT_MUTED};
use super::widgets::{
    card_frame, child_at, drop_zone, hline, native_status, port_badge, port_status, primary_button,
    segmented, tab, COMPILE_NATIVE,
};

const CHAT_CHAR_LIMIT: usize = 280;
const CHAT_MIN_HEIGHT: f32 = 96.0;

#[derive(Debug, Default)]
pub(super) struct DrawerState {
    pub tab: DrawerTab,
    pub chat_input: String,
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
            ui.add_space(6.0);
            let link = ui.add_enabled(snapshot.room.is_some(), egui::Button::new("Copy Room Link"));
            if link.clicked() {
                commands.push(CouchCommand::CopyRoomLink);
            }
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
            if let Some(states) = &snapshot.save_states {
                draw_save_states(ui, states, commands);
            }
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
            egui::ScrollArea::vertical()
                .id_salt("fn64-drawer-chat")
                .auto_shrink([false, false])
                .max_height(ui.available_height().max(CHAT_MIN_HEIGHT))
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in snapshot.chat {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(line.author).strong().color(EMERALD));
                            ui.label(line.text);
                        });
                    }
                });
        });

    let mut lower_ui = child_at(ui, lower);
    let ui = &mut lower_ui;
    ui.add_space(6.0);
    let field = ui.add_enabled(
        snapshot.room.is_some(),
        egui::TextEdit::singleline(&mut state.chat_input)
            .hint_text("Message room...")
            .margin(egui::Margin::symmetric(10, 7))
            .desired_width(f32::INFINITY)
            .char_limit(CHAT_CHAR_LIMIT),
    );
    if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        let text = state.chat_input.trim();
        if !text.is_empty() && snapshot.room.is_some() {
            commands.push(CouchCommand::SendChat(text.to_owned()));
            state.chat_input.clear();
        }
        field.request_focus();
    }
    telemetry_pill(ui, snapshot);
    ptt_held
}

fn draw_save_states(ui: &mut Ui, states: &SaveStates<'_>, commands: &mut Vec<CouchCommand>) {
    section(ui, "SAVE STATES");
    let slots = StateSlot::ALL.map(|slot| (slot, slot.label()));
    if let Some(slot) = segmented(ui, states.active, &slots) {
        commands.push(CouchCommand::SelectStateSlot(slot));
    }
    let saved = states.saved[states.active.index()];
    ui.horizontal_wrapped(|ui| {
        if primary_button(ui, "Save").on_hover_text("F5").clicked() {
            commands.push(CouchCommand::SaveState(states.active));
        }
        let load = ui.add_enabled(saved.is_some(), egui::Button::new("Load"));
        if load.on_hover_text("F9").clicked() {
            commands.push(CouchCommand::LoadState(states.active));
        }
        let caption = saved.unwrap_or("Empty");
        ui.label(RichText::new(caption).small().color(TEXT_MUTED));
    });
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
    if snapshot.engine == EngineMode::InstantPlay {
        native_status(ui, snapshot.native, true);
        let action = if snapshot.native == NativeStatus::Ready {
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

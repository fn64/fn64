//! Save-state slot cards, pinned amber Auto-Save card, horizontal 4-slot Quick
//! Drawer strip, live "now" preview, and one-click Undo/Redo Load banner.

use egui::{
    Align2, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use super::focus::FocusZone;
#[cfg(test)]
use super::focus::FocusZoneId;
use super::glyphs::{draw_footer_hint_bar, UiAction, UiActionHint};
use super::model::{CouchCommand, GameSnapshot, InputGlyphSet, SaveChipChoice, StateSlot};
use super::save_model::{
    AutoSaveCard, SaveManagerView, SaveStateBindings, SaveStates, SaveStatesAvailability,
    SlotCardState, ThumbnailImage, UndoBanner, UnloadableReason, THUMBNAIL_HEIGHT,
    THUMBNAIL_WIDTH,
};
use super::theme::{
    mono_medium, ui_medium, ui_regular, ui_semibold, BUILDING, CANVAS, FOCUS_RING, HAIRLINE,
    HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{card_frame, primary_button, secondary_button, status_dot};

const DEFAULT_UNAVAILABLE_REASON: &str = "Save states are not available in this session.";

fn unloadable_note(reason: Option<UnloadableReason>) -> &'static str {
    reason.unwrap_or(UnloadableReason::Incompatible).player_note()
}

#[derive(Default)]
pub(super) struct SaveCardsState {
    live_texture: Option<(u64, egui::TextureHandle)>,
    auto_save_texture: Option<(u64, egui::TextureHandle)>,
    slot_textures: [Option<(u64, egui::TextureHandle)>; 4],
    texture_uploads: u64,
}

impl std::fmt::Debug for SaveCardsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveCardsState")
            .field("live_id", &self.live_texture.as_ref().map(|(id, _)| *id))
            .field(
                "auto_save_id",
                &self.auto_save_texture.as_ref().map(|(id, _)| *id),
            )
            .field(
                "slot_ids",
                &self
                    .slot_textures
                    .each_ref()
                    .map(|entry| entry.as_ref().map(|(id, _)| *id)),
            )
            .field("texture_uploads", &self.texture_uploads)
            .finish()
    }
}

impl SaveCardsState {
    pub(super) fn texture_uploads(&self) -> u64 {
        self.texture_uploads
    }
}

pub(super) fn format_bindings_summary(bindings: SaveStateBindings<'_>) -> String {
    match (bindings.save_key, bindings.load_key) {
        (Some(save), Some(load)) => format!("{save} Save / {load} Load"),
        (Some(save), None) => format!("{save} Save / Load unbound"),
        (None, Some(load)) => format!("Save unbound / {load} Load"),
        (None, None) => "No save/load hotkeys".to_owned(),
    }
}

fn format_bindings_badge(bindings: SaveStateBindings<'_>) -> String {
    match (bindings.save_key, bindings.load_key) {
        (Some(save), Some(load)) => format!("{save} / {load}"),
        (Some(save), None) => format!("{save} / —"),
        (None, Some(load)) => format!("— / {load}"),
        (None, None) => "No hotkeys".to_owned(),
    }
}

fn save_hotkey_tooltip(bindings: SaveStateBindings<'_>) -> String {
    bindings
        .save_key
        .map(str::to_owned)
        .unwrap_or_else(|| bindings.note.unwrap_or("No save hotkey").to_owned())
}

fn load_hotkey_tooltip(bindings: SaveStateBindings<'_>) -> String {
    bindings
        .load_key
        .map(str::to_owned)
        .unwrap_or_else(|| bindings.note.unwrap_or("No load hotkey").to_owned())
}

#[allow(dead_code)]
pub(super) fn quick_save_button(
    ui: &mut Ui,
    states: Option<&SaveStates<'_>>,
    commands: &mut Vec<CouchCommand>,
) {
    let Some(states) =
        states.filter(|s| matches!(s.availability, SaveStatesAvailability::Available))
    else {
        return;
    };
    let slot = states.active;
    let enabled = matches!(
        states.cards[slot.index()],
        SlotCardState::Empty | SlotCardState::Filled { .. }
    );
    if ui
        .add_enabled_ui(enabled, |ui| super::widgets::secondary_button(ui, "Save"))
        .inner
        .on_hover_text(format!(
            "Save Slot {} / {}",
            slot.label(),
            save_hotkey_tooltip(states.bindings)
        ))
        .clicked()
    {
        commands.push(CouchCommand::SaveState(slot));
    }
}

/// Horizontal 4-slot visual save-state strip rendered inside the Floating `F1`
/// Quick Drawer (Comp `02`): thumbnails for slots 1–4 + `Save Slot N` /
/// `Load Slot N` / `Undo` actions. Never uploads `live_preview`.
/// Returns `true` when the player clicked to open the full Save Manager sub-view.
#[allow(dead_code)]
pub(super) fn draw_quick_save_strip(
    ui: &mut Ui,
    states: Option<&SaveStates<'_>>,
    state: &mut SaveCardsState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut open_manager = false;
    let Some(states) = states else {
        draw_unavailable_banner(ui, DEFAULT_UNAVAILABLE_REASON);
        return false;
    };
    if let SaveStatesAvailability::Unavailable { reason } = states.availability {
        draw_unavailable_banner(ui, reason);
        return false;
    }

    // Section header + live hotkey readout.
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Save States")
                .font(ui_semibold(13.0))
                .color(TEXT),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if ui
                .add(
                    egui::Button::new(
                        RichText::new("All ›")
                            .font(ui_medium(11.5))
                            .color(TEXT_SECONDARY),
                    )
                    .frame(false),
                )
                .clicked()
            {
                open_manager = true;
            }
            ui.label(
                RichText::new(format_bindings_summary(states.bindings))
                    .font(mono_medium(11.0))
                    .color(TEXT_MUTED),
            );
        });
    });

    ui.add_space(4.0);
    let gap = 8.0;
    let slot_w = ((ui.available_width() - 3.0 * gap) / 4.0).max(56.0);
    let thumb_h = (slot_w * 0.72).clamp(40.0, 64.0);

    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for slot in StateSlot::ALL {
            let idx = slot.index();
            let active = states.active == slot;
            let card = states.cards[idx];
            let thumb = match card {
                SlotCardState::Filled { thumbnail, .. }
                | SlotCardState::Loading { thumbnail, .. } => thumbnail,
                SlotCardState::Empty | SlotCardState::Unavailable { .. } => None,
            };
            let tex_name = format!("fn64-save-slot-{}", slot.label());
            let thumb_id = sync_texture(
                ui.ctx(),
                &mut state.slot_textures[idx],
                &tex_name,
                thumb,
                &mut state.texture_uploads,
            );
            ui.vertical(|ui| {
                ui.set_width(slot_w);
                ui.spacing_mut().item_spacing.y = 3.0;
                let (rect, resp) = ui.allocate_exact_size(
                    Vec2::new(slot_w, thumb_h),
                    Sense::CLICK | Sense::FOCUSABLE,
                );
                let radius = CornerRadius::same(7);
                ui.painter().rect_filled(rect, radius, SURFACE_ELEVATED);
                if let Some(tex) = thumb_id {
                    let dimmed = matches!(card, SlotCardState::Loading { .. });
                    let tint = if dimmed {
                        Color32::from_rgba_unmultiplied(160, 160, 160, 200)
                    } else {
                        Color32::WHITE
                    };
                    ui.painter().image(
                        tex,
                        rect,
                        Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        tint,
                    );
                } else {
                    let label = match card {
                        SlotCardState::Empty => "Empty",
                        SlotCardState::Filled { .. } => "Saved",
                        SlotCardState::Loading { status, .. } => status,
                        SlotCardState::Unavailable { .. } => "N/A",
                    };
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        label,
                        ui_regular(10.5),
                        TEXT_MUTED,
                    );
                }
                // Slot number pill top-left inside thumbnail.
                let badge = Rect::from_min_size(
                    egui::pos2(rect.left() + 4.0, rect.top() + 4.0),
                    Vec2::new(16.0, 15.0),
                );
                ui.painter().rect_filled(
                    badge,
                    CornerRadius::same(4),
                    Color32::from_rgba_unmultiplied(6, 7, 10, 210),
                );
                ui.painter().text(
                    badge.center(),
                    Align2::CENTER_CENTER,
                    slot.label(),
                    mono_medium(10.0),
                    if active { FOCUS_RING } else { TEXT_SECONDARY },
                );

                let stroke = if active || resp.has_focus() {
                    Stroke::new(1.8, FOCUS_RING)
                } else if resp.hovered() {
                    Stroke::new(1.0, HAIRLINE_STRONG)
                } else {
                    Stroke::new(1.0, HAIRLINE)
                };
                ui.painter()
                    .rect_stroke(rect, radius, stroke, StrokeKind::Inside);

                let activated = resp.clicked()
                    || (resp.has_focus()
                        && ui.input(|i| {
                            i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter)
                        }));
                if activated && !active {
                    commands.push(CouchCommand::SelectStateSlot(slot));
                }

                let caption = match card {
                    SlotCardState::Filled { relative_time, .. } => relative_time.to_owned(),
                    SlotCardState::Empty => format!("Slot {}", slot.label()),
                    SlotCardState::Loading { status, .. } => status.to_owned(),
                    SlotCardState::Unavailable { .. } => "Unavailable".to_owned(),
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(caption)
                            .font(ui_regular(10.5))
                            .color(if active { TEXT_SECONDARY } else { TEXT_MUTED }),
                    )
                    .truncate(),
                );
            });
        }
    });

    // Quick action bar for the active slot + Undo/Redo.
    let active_slot = states.active;
    let active_card = states.cards[active_slot.index()];
    let transition_busy = states.undo_banner.is_some_and(|b| b.busy)
        || states
            .cards
            .iter()
            .any(|c| matches!(c, SlotCardState::Loading { .. }));
    let can_load = matches!(active_card, SlotCardState::Filled { .. }) && !transition_busy;
    let can_undo = states.undo_banner.is_some_and(|b| b.can_undo && !b.busy);
    let can_redo = states.undo_banner.is_some_and(|b| b.can_redo && !b.busy);

    ui.add_space(6.0);
    let avail = ui.available_width();
    let undo_w = 64.0;
    let redo_w = if can_redo { 64.0 } else { 0.0 };
    let gaps = if can_redo { 18.0 } else { 12.0 };
    let primary_w = (avail - undo_w - redo_w - gaps + 6.0).max(88.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let load_label = format!("Load Slot {}", active_slot.label());
        let quick_btn = |label: &str, w: f32| {
            egui::Button::new(RichText::new(label).font(ui_medium(12.5)).color(TEXT))
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(w, 30.0))
        };
        if ui
            .add_enabled(can_load, quick_btn(&load_label, primary_w))
            .on_hover_text(load_hotkey_tooltip(states.bindings))
            .clicked()
        {
            commands.push(CouchCommand::LoadState(active_slot));
        }
        if ui
            .add_enabled(can_undo, quick_btn("Undo", undo_w))
            .clicked()
        {
            commands.push(CouchCommand::UndoLoad);
        }
        if can_redo && ui.add(quick_btn("Redo", redo_w)).clicked() {
            commands.push(CouchCommand::RedoLoad);
        }
    });

    if let SlotCardState::Filled { loadable: false, .. } = active_card {
        ui.label(
            RichText::new(unloadable_note(states.unloadable_reasons[active_slot.index()]))
                .font(ui_regular(11.0))
                .color(BUILDING),
        );
    }

    if let Some(note) = states.bindings.note {
        ui.label(
            RichText::new(note)
                .font(ui_regular(11.0))
                .color(TEXT_MUTED),
        );
    }

    open_manager
}

/// Compact active save-state summary card shown inside the Docked Couch tab so
/// the active slot, its thumbnail, actual hotkeys, and restriction state stay
/// visible without leaving the default drawer view. Never uploads `live_preview`.
/// Returns `true` when the player clicked to jump to the full Saves tab.
#[allow(dead_code)]
pub(super) fn draw_active_save_summary(
    ui: &mut Ui,
    states: &SaveStates<'_>,
    state: &mut SaveCardsState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut open_saves = false;
    if let SaveStatesAvailability::Unavailable { reason } = states.availability {
        card_frame()
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    status_dot(ui, BUILDING);
                    ui.label(
                        RichText::new("Save states unavailable")
                            .font(ui_semibold(12.5))
                            .color(TEXT),
                    );
                });
                ui.label(
                    RichText::new(reason)
                        .font(ui_regular(12.0))
                        .color(TEXT_MUTED),
                );
            });
        return false;
    }

    let slot = states.active;
    let index = slot.index();
    let card = states.cards[index];
    let thumb = match card {
        SlotCardState::Filled { thumbnail, .. } | SlotCardState::Loading { thumbnail, .. } => {
            thumbnail
        }
        SlotCardState::Empty | SlotCardState::Unavailable { .. } => None,
    };
    let tex_name = format!("fn64-save-slot-{}", slot.label());
    let thumb_id = sync_texture(
        ui.ctx(),
        &mut state.slot_textures[index],
        &tex_name,
        thumb,
        &mut state.texture_uploads,
    );
    let transition_busy = states.undo_banner.is_some_and(|banner| banner.busy)
        || states
            .cards
            .iter()
            .any(|card| matches!(card, SlotCardState::Loading { .. }));

    ui.push_id(("fn64-couch-active-save", index), |ui| {
        card_frame()
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("ACTIVE SAVE")
                            .font(ui_semibold(11.5))
                            .color(TEXT_MUTED),
                    );
                    ui.label(
                        RichText::new(format!("Slot {}", slot.label()))
                            .font(ui_semibold(12.0))
                            .color(TEXT),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("All Slots").clicked() {
                            open_saves = true;
                        }
                    });
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let (placeholder, dimmed) = match card {
                        SlotCardState::Empty => ("Empty", false),
                        SlotCardState::Filled { .. } => ("No preview", false),
                        SlotCardState::Loading { status, .. } => (status, true),
                        SlotCardState::Unavailable { .. } => ("Unavailable", true),
                    };
                    paint_thumbnail_box(
                        ui,
                        Vec2::new(72.0, 54.0),
                        thumb_id,
                        placeholder,
                        dimmed,
                    );
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        match card {
                            SlotCardState::Empty => {
                                ui.label(
                                    RichText::new("Empty")
                                        .font(ui_regular(12.0))
                                        .color(TEXT_MUTED),
                                );
                            }
                            SlotCardState::Filled {
                                relative_time,
                                absolute_time,
                                loadable,
                                ..
                            } => {
                                ui.label(
                                    RichText::new(relative_time)
                                        .font(ui_medium(12.0))
                                        .color(TEXT),
                                )
                                .on_hover_text(absolute_time);
                                if !loadable {
                                    ui.label(
                                        RichText::new(unloadable_note(
                                            states.unloadable_reasons[states.active.index()],
                                        ))
                                        .font(ui_regular(11.0))
                                        .color(BUILDING),
                                    );
                                }
                            }
                            SlotCardState::Loading { status, .. } => {
                                ui.label(
                                    RichText::new(status)
                                        .font(ui_medium(12.0))
                                        .color(TEXT_SECONDARY),
                                );
                            }
                            SlotCardState::Unavailable { reason } => {
                                ui.label(
                                    RichText::new("Unavailable")
                                        .font(ui_semibold(12.0))
                                        .color(TEXT_SECONDARY),
                                );
                                ui.label(
                                    RichText::new(reason)
                                        .font(ui_regular(11.5))
                                        .color(TEXT_MUTED),
                                );
                            }
                        }
                        ui.label(
                            RichText::new(format_bindings_summary(states.bindings))
                                .font(mono_medium(11.0))
                                .color(TEXT_MUTED),
                        );
                        if let Some(note) = states.bindings.note {
                            ui.label(
                                RichText::new(note)
                                    .font(ui_regular(11.5))
                                    .color(TEXT_SECONDARY),
                            );
                        }
                        let (primary, can_save, can_load) = match card {
                            SlotCardState::Empty => (PrimaryAction::Save, true, false),
                            SlotCardState::Filled { loadable, .. } => (
                                if loadable {
                                    PrimaryAction::Load
                                } else {
                                    PrimaryAction::None
                                },
                                true,
                                !transition_busy,
                            ),
                            SlotCardState::Loading { .. } | SlotCardState::Unavailable { .. } => {
                                (PrimaryAction::None, false, false)
                            }
                        };
                        slot_actions(
                            ui,
                            slot,
                            primary,
                            can_save,
                            can_load,
                            states.bindings,
                            commands,
                        );
                    });
                });
            });
    });
    open_saves
}

#[cfg(test)]
pub(super) fn draw_saves_tab(
    ui: &mut Ui,
    states: Option<&SaveStates<'_>>,
    glyph_set: InputGlyphSet,
    state: &mut SaveCardsState,
    commands: &mut Vec<CouchCommand>,
) {
    let mut zone = FocusZone::new(FocusZoneId::SAVES);
    draw_saves_tab_with_focus(ui, states, glyph_set, state, &mut zone, commands);
}

#[allow(dead_code)]
pub(super) fn draw_saves_tab_with_focus(
    ui: &mut Ui,
    states: Option<&SaveStates<'_>>,
    glyph_set: InputGlyphSet,
    state: &mut SaveCardsState,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let Some(states) = states else {
        draw_unavailable_banner(ui, DEFAULT_UNAVAILABLE_REASON);
        return;
    };
    if let SaveStatesAvailability::Unavailable { reason } = states.availability {
        draw_unavailable_banner(ui, reason);
        return;
    }

    let show_keyboard_hotkeys = glyph_set == InputGlyphSet::KeyboardMouse;
    draw_now_preview(ui, states, show_keyboard_hotkeys, state);
    if let Some(banner) = states.undo_banner {
        ui.add_space(8.0);
        draw_undo_banner(
            ui,
            banner,
            states.undo_depth,
            states.redo_depth,
            Some(zone),
            commands,
        );
    }
    if let Some(note) = states.history_note {
        ui.add_space(8.0);
        ui.label(
            RichText::new(note)
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
        );
    }
    ui.add_space(10.0);
    ui.label(
        RichText::new("SAVE SLOTS")
            .font(ui_semibold(11.5))
            .color(TEXT_MUTED),
    );
    ui.add_space(4.0);

    let transition_busy = states.undo_banner.is_some_and(|banner| banner.busy)
        || states
            .cards
            .iter()
            .any(|card| matches!(card, SlotCardState::Loading { .. }));

    for slot in StateSlot::ALL {
        let index = slot.index();
        let active = states.active == slot;
        draw_slot_card(
            ui,
            slot,
            active,
            transition_busy,
            states.cards[index],
            states.unloadable_reasons[index],
            states.bindings,
            show_keyboard_hotkeys,
            &mut state.slot_textures[index],
            &mut state.texture_uploads,
            Some(zone),
            commands,
        );
        ui.add_space(8.0);
    }
    let show_files = secondary_button(ui, "Show Save Files");
    zone.register(show_files.id);
    if show_files.clicked() {
        commands.push(CouchCommand::ShowSaveFiles { id: None });
    }
}

/// Render the full Save States drawer panel: pinned amber `AUTO-SAVE` card +
/// `Auto-save every 5 min & on exit` toggle, 4 visual manual slot cards,
/// persistent `Undo Load` bar, and single-device-pure footer hints, registering
/// every interactive control into `zone` (`FocusZoneId::SAVES`).
#[allow(dead_code)]
pub(crate) fn draw_saves_manager_from_snapshot(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    state: &mut SaveCardsState,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let view = SaveManagerView::from_game_snapshot(snapshot);
    draw_saves_manager(ui, &view, state, zone, commands);
    ui.add_space(10.0);
    draw_battery_save_card(ui, snapshot, zone, commands);
    if let Some(current_chip) = snapshot.save_chip_choice {
        ui.add_space(10.0);
        draw_save_chip_picker(
            ui,
            current_chip,
            snapshot.save_chip,
            snapshot.save_chip_restart_required,
            snapshot.in_match,
            zone,
            commands,
        );
    }
}

fn draw_battery_save_card(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    ui.label(
        RichText::new("BATTERY SAVE")
            .font(ui_semibold(11.0))
            .color(TEXT_MUTED),
    );
    ui.add_space(4.0);
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        if let Some(chip) = snapshot.save_chip.filter(|s| !s.is_empty()) {
            ui.label(
                RichText::new(format!("Cartridge save: {chip}"))
                    .font(ui_regular(11.5))
                    .color(TEXT_SECONDARY),
            );
            ui.add_space(6.0);
        }
        let spacing = 6.0;
        let btn_w = ((ui.available_width() - spacing * 2.0) / 3.0).max(62.0);
        let action_btn = |ui: &mut Ui, label: &str, enabled: bool| {
            let resp = ui.add_enabled(
                enabled,
                egui::Button::new(
                    RichText::new(label)
                        .font(ui_medium(12.0))
                        .color(if enabled { TEXT } else { TEXT_MUTED }),
                )
                .min_size(Vec2::new(btn_w, 30.0))
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                .corner_radius(CornerRadius::same(8)),
            );
            super::widgets::paint_focus_ring(ui, &resp);
            resp
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = spacing;
            let reveal = action_btn(ui, "Reveal", true)
                .on_hover_text("Open save files folder");
            zone.register_enabled(reveal.id, reveal.enabled());
            if reveal.clicked() {
                commands.push(CouchCommand::ShowSaveFiles { id: None });
            }

            let import_enabled = !snapshot.in_match;
            let import = action_btn(ui, "Import", import_enabled).on_hover_text(
                if import_enabled {
                    "Import a battery save file (backs up existing save first)"
                } else {
                    "Locked during online matches"
                },
            );
            zone.register_enabled(import.id, import.enabled());
            if import.clicked() {
                commands.push(CouchCommand::ImportBatterySave);
            }

            let export = action_btn(ui, "Export", true)
                .on_hover_text("Export this game's battery save file");
            zone.register_enabled(export.id, export.enabled());
            if export.clicked() {
                commands.push(CouchCommand::ExportBatterySave);
            }
        });
    });
}

fn draw_save_chip_picker(
    ui: &mut Ui,
    current: SaveChipChoice,
    detected: Option<&str>,
    restart_required: bool,
    locked_in_match: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    ui.label(
        RichText::new("SAVE CHIP")
            .font(ui_semibold(11.0))
            .color(TEXT_MUTED),
    );
    ui.add_space(4.0);
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        if let Some(active) = detected.filter(|s| !s.is_empty()) {
            ui.label(
                RichText::new(format!("Active: {active}"))
                    .font(ui_regular(11.5))
                    .color(TEXT_MUTED),
            );
        }
        let combo = ui.add_enabled_ui(!locked_in_match, |ui| {
            egui::ComboBox::from_id_salt("fn64-drawer-save-chip")
                .selected_text(current.label())
                .show_ui(ui, |ui| {
                    for chip in SaveChipChoice::ALL {
                        if ui.selectable_label(chip == current, chip.label()).clicked()
                            && chip != current
                        {
                            commands.push(CouchCommand::SetGameSaveChip { id: None, chip });
                        }
                    }
                })
        });
        zone.register_enabled(combo.inner.response.id, !locked_in_match);
        if locked_in_match {
            ui.label(
                RichText::new("Leave the online match to change the save chip.")
                    .font(ui_regular(11.0))
                    .color(TEXT_MUTED),
            );
        } else if restart_required {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Restart required for the new save chip to take effect.")
                        .font(ui_regular(11.5))
                        .color(BUILDING),
                );
                let restart = secondary_button(ui, "Restart Now");
                zone.register(restart.id);
                if restart.clicked() {
                    commands.push(CouchCommand::RestartForAccessory);
                }
            });
        }
    });
}

#[allow(dead_code)]
pub(crate) fn draw_saves_manager(
    ui: &mut Ui,
    view: &SaveManagerView<'_>,
    state: &mut SaveCardsState,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let Some(states) = view.states else {
        draw_unavailable_banner(ui, DEFAULT_UNAVAILABLE_REASON);
        return;
    };
    if let SaveStatesAvailability::Unavailable { reason } = states.availability {
        draw_unavailable_banner(ui, reason);
        return;
    }

    let transition_busy = states.undo_banner.is_some_and(|banner| banner.busy)
        || matches!(view.auto_save.slot, SlotCardState::Loading { .. })
        || states
            .cards
            .iter()
            .any(|card| matches!(card, SlotCardState::Loading { .. }));

    let show_keyboard_hotkeys = view.glyph_set == InputGlyphSet::KeyboardMouse;
    if states.live_preview.is_some() {
        draw_now_preview(ui, states, show_keyboard_hotkeys, state);
        ui.add_space(8.0);
    }

    // 1. Pinned amber AUTO-SAVE card + inline interval/exit toggle.
    draw_pinned_auto_save_card(
        ui,
        view.auto_save,
        transition_busy,
        &mut state.auto_save_texture,
        &mut state.texture_uploads,
        zone,
        commands,
    );

    ui.add_space(10.0);
    ui.label(
        RichText::new("MANUAL SLOTS")
            .font(ui_semibold(11.0))
            .color(TEXT_MUTED),
    );
    ui.add_space(4.0);

    // 2. Manual visual thumbnail slot cards (Slots 1-4).
    for slot in StateSlot::ALL {
        let index = slot.index();
        let active = states.active == slot;
        draw_slot_card(
            ui,
            slot,
            active,
            transition_busy,
            states.cards[index],
            states.unloadable_reasons[index],
            states.bindings,
            show_keyboard_hotkeys,
            &mut state.slot_textures[index],
            &mut state.texture_uploads,
            Some(zone),
            commands,
        );
        ui.add_space(8.0);
    }

    // 3. Persistent Undo Load / Redo bar.
    if let Some(banner) = states.undo_banner {
        draw_undo_banner(
            ui,
            banner,
            states.undo_depth,
            states.redo_depth,
            Some(zone),
            commands,
        );
        ui.add_space(8.0);
    }
    if let Some(note) = states.history_note {
        ui.label(
            RichText::new(note)
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
        );
        ui.add_space(6.0);
    }

    // 4. Single-device-pure footer hint bar.
    draw_footer_hint_bar(
        ui,
        view.glyph_set,
        &[
            UiActionHint::new(UiAction::Navigate, "Slot"),
            UiActionHint::new(UiAction::Select, "Load"),
            UiActionHint::new(UiAction::Screenshot, "Capture"),
        ],
    );
}

fn draw_pinned_auto_save_card(
    ui: &mut Ui,
    auto_save: AutoSaveCard<'_>,
    transition_busy: bool,
    cached_tex: &mut Option<(u64, egui::TextureHandle)>,
    uploads: &mut u64,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let thumb = match auto_save.slot {
        SlotCardState::Filled { thumbnail, .. } | SlotCardState::Loading { thumbnail, .. } => {
            thumbnail
        }
        SlotCardState::Empty | SlotCardState::Unavailable { .. } => None,
    };
    let thumb_id = sync_texture(ui.ctx(), cached_tex, "fn64-save-auto-slot", thumb, uploads);
    let available = auto_save.availability.is_available();
    let can_load = available
        && !transition_busy
        && matches!(auto_save.slot, SlotCardState::Filled { loadable: true, .. });
    let amber_border = Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 120);

    ui.push_id("fn64-save-auto-card", |ui| {
        egui::Frame::new()
            .fill(SURFACE_ELEVATED)
            .stroke(Stroke::new(1.2, if available { amber_border } else { HAIRLINE }))
            .corner_radius(CornerRadius::same(11))
            .inner_margin(egui::Margin::same(11))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let thumb_size = Vec2::new(88.0, 66.0);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let (placeholder, dimmed) = match auto_save.slot {
                        SlotCardState::Empty => ("Empty", false),
                        SlotCardState::Filled { .. } => ("No preview", false),
                        SlotCardState::Loading { status, .. } => (status, true),
                        SlotCardState::Unavailable { .. } => ("Unavailable", true),
                    };
                    let rect =
                        paint_thumbnail_box(ui, thumb_size, thumb_id, placeholder, dimmed);
                    // Top-left "AUTO" badge inside thumbnail.
                    let tag = Rect::from_min_size(
                        Pos2::new(rect.left() + 4.0, rect.top() + 4.0),
                        Vec2::new(34.0, 14.0),
                    );
                    ui.painter().rect_filled(
                        tag,
                        CornerRadius::same(4),
                        Color32::from_rgba_unmultiplied(6, 7, 10, 215),
                    );
                    ui.painter().text(
                        tag.center(),
                        Align2::CENTER_CENTER,
                        "AUTO",
                        mono_medium(9.5),
                        BUILDING,
                    );

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Auto-Save")
                                    .font(ui_semibold(13.5))
                                    .color(TEXT),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let pill_fill = Color32::from_rgba_unmultiplied(
                                        BUILDING.r(),
                                        BUILDING.g(),
                                        BUILDING.b(),
                                        34,
                                    );
                                    let pill_stroke = Color32::from_rgba_unmultiplied(
                                        BUILDING.r(),
                                        BUILDING.g(),
                                        BUILDING.b(),
                                        115,
                                    );
                                    egui::Frame::new()
                                        .fill(pill_fill)
                                        .stroke(Stroke::new(1.0, pill_stroke))
                                        .corner_radius(CornerRadius::same(5))
                                        .inner_margin(egui::Margin::symmetric(6, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new("AUTO-SAVE")
                                                    .font(mono_medium(10.0))
                                                    .color(BUILDING),
                                            );
                                        });
                                },
                            );
                        });

                        match auto_save.slot {
                            SlotCardState::Empty => {
                                ui.label(
                                    RichText::new("No auto-save stored yet")
                                        .font(ui_regular(11.5))
                                        .color(TEXT_MUTED),
                                );
                            }
                            SlotCardState::Filled {
                                relative_time,
                                absolute_time,
                                play_time,
                                loadable,
                                ..
                            } => {
                                let meta = match play_time {
                                    Some(pt) => format!("{relative_time} / {pt} play time"),
                                    None => relative_time.to_owned(),
                                };
                                ui.label(
                                    RichText::new(meta)
                                        .font(ui_regular(11.5))
                                        .color(TEXT_SECONDARY),
                                )
                                .on_hover_text(absolute_time);
                                if !loadable {
                                    ui.label(
                                        RichText::new(unloadable_note(auto_save.unloadable_reason))
                                            .font(ui_regular(11.0))
                                            .color(BUILDING),
                                    );
                                }
                            }
                            SlotCardState::Loading { status, .. } => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new(status)
                                            .font(ui_medium(11.5))
                                            .color(TEXT_SECONDARY),
                                    );
                                });
                            }
                            SlotCardState::Unavailable { reason } => {
                                ui.label(
                                    RichText::new(reason)
                                        .font(ui_regular(11.5))
                                        .color(TEXT_MUTED),
                                );
                            }
                        }

                        let load_resp = ui.add_enabled(
                            can_load,
                            egui::Button::new(
                                RichText::new("Load Auto-Save")
                                    .font(ui_semibold(12.5))
                                    .color(if can_load { CANVAS } else { TEXT_MUTED }),
                            )
                            .fill(if can_load { FOCUS_RING } else { SURFACE })
                            .stroke(if can_load {
                                Stroke::NONE
                            } else {
                                Stroke::new(1.0, HAIRLINE)
                            })
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(ui.available_width(), 28.0)),
                        );
                        zone.register_enabled(load_resp.id, can_load);
                        if load_resp.clicked() && can_load {
                            commands.push(CouchCommand::LoadAutoSave);
                        }
                    });
                });

                ui.add_space(8.0);
                let line_rect = ui.available_rect_before_wrap();
                let y = ui.cursor().top();
                ui.painter().line_segment(
                    [Pos2::new(line_rect.left(), y), Pos2::new(line_rect.right(), y)],
                    Stroke::new(1.0, HAIRLINE),
                );
                ui.add_space(7.0);

                // Inline "Auto-save every 5 min & on exit" toggle.
                ui.horizontal(|ui| {
                    let toggle_label = format!(
                        "Auto-save every {} min & on exit",
                        auto_save.interval_minutes.max(1)
                    );
                    ui.label(
                        RichText::new(toggle_label)
                            .font(ui_regular(12.0))
                            .color(if available { TEXT_SECONDARY } else { TEXT_MUTED }),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let sense = if available {
                            Sense::CLICK | Sense::FOCUSABLE
                        } else {
                            Sense::hover()
                        };
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(34.0, 18.0), sense);
                        zone.register_enabled(resp.id, available);
                        let effective_on = available && auto_save.enabled;
                        let track_fill = if !available {
                            SURFACE
                        } else if effective_on {
                            BUILDING
                        } else {
                            RAISED
                        };
                        let track_stroke = if available && resp.has_focus() {
                            Stroke::new(1.5, FOCUS_RING)
                        } else if available && resp.hovered() {
                            Stroke::new(1.0, HAIRLINE_STRONG)
                        } else {
                            Stroke::new(1.0, HAIRLINE)
                        };
                        ui.painter().rect(
                            rect,
                            CornerRadius::same(9),
                            track_fill,
                            track_stroke,
                            StrokeKind::Inside,
                        );
                        let knob_x = if effective_on {
                            rect.right() - 9.0
                        } else {
                            rect.left() + 9.0
                        };
                        let knob_color = if !available {
                            TEXT_MUTED
                        } else if effective_on {
                            CANVAS
                        } else {
                            TEXT_SECONDARY
                        };
                        ui.painter()
                            .circle_filled(Pos2::new(knob_x, rect.center().y), 6.0, knob_color);
                        let activated = available
                            && (resp.clicked()
                                || (resp.has_focus()
                                    && ui.input(|i| {
                                        i.key_pressed(egui::Key::Space)
                                            || i.key_pressed(egui::Key::Enter)
                                    })));
                        if activated {
                            commands.push(CouchCommand::SetAutoSaveEnabled(!auto_save.enabled));
                        }
                    });
                });

                if let Some(reason) = auto_save.availability.reason() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(reason)
                            .font(ui_regular(11.0))
                            .color(BUILDING),
                    );
                }
            });
    });
}

fn draw_unavailable_banner(ui: &mut Ui, reason: &str) {
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            status_dot(ui, BUILDING);
            ui.label(
                RichText::new("Save states unavailable")
                    .font(ui_semibold(13.0))
                    .color(TEXT),
            );
        });
        ui.add_space(4.0);
        ui.label(RichText::new(reason).color(TEXT_MUTED));
    });
}

fn draw_now_preview(
    ui: &mut Ui,
    states: &SaveStates<'_>,
    show_keyboard_hotkeys: bool,
    state: &mut SaveCardsState,
) {
    let thumb_id = sync_texture(
        ui.ctx(),
        &mut state.live_texture,
        "fn64-save-now-preview",
        states.live_preview,
        &mut state.texture_uploads,
    );

    card_frame()
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                status_dot(ui, READY);
                ui.label(
                    RichText::new("NOW")
                        .font(ui_semibold(11.5))
                        .color(TEXT_SECONDARY),
                );
                if let Some(play_time) = states.live_play_time {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(play_time)
                                .font(mono_medium(11.5))
                                .color(TEXT_MUTED),
                        );
                    });
                }
            });
            ui.add_space(6.0);
            let thumb_size = card_thumb_size(ui.available_width());
            ui.horizontal(|ui| {
                paint_thumbnail_box(ui, thumb_size, thumb_id, "Waiting for frame…", false);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.label(
                        RichText::new(format!("Active: Slot {}", states.active.label()))
                            .font(ui_semibold(13.0))
                            .color(TEXT),
                    );
                    ui.label(
                        RichText::new("Live preview")
                            .font(ui_regular(12.0))
                            .color(TEXT_MUTED),
                    );
                    if show_keyboard_hotkeys {
                        ui.label(
                            RichText::new(format_bindings_summary(states.bindings))
                                .font(mono_medium(11.0))
                                .color(TEXT_MUTED),
                        );
                    }
                    if let Some(note) = states.bindings.note {
                        ui.label(
                            RichText::new(note)
                                .font(ui_regular(11.5))
                                .color(TEXT_SECONDARY),
                        );
                    }
                });
            });
        });
}

fn draw_undo_banner(
    ui: &mut Ui,
    banner: UndoBanner<'_>,
    undo_depth: usize,
    redo_depth: usize,
    mut zone: Option<&mut FocusZone>,
    commands: &mut Vec<CouchCommand>,
) {
    egui::Frame::new()
        .fill(SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let button_padding = Vec2::new(10.0, 4.0);
            let row_height =
                ui.text_style_height(&egui::TextStyle::Button) + 2.0 * button_padding.y + 2.0;
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().button_padding = button_padding;
                    ui.label(
                        RichText::new(banner.label)
                            .font(ui_semibold(13.0))
                            .color(TEXT),
                    );
                    if banner.can_undo {
                        let hover = if undo_depth == 1 {
                            "Step back to the previous state (1 undo step available)".to_owned()
                        } else {
                            format!("Step back one state ({undo_depth} undo steps available)")
                        };
                        let button = ui
                            .add_enabled(
                                !banner.busy,
                                egui::Button::new(
                                    RichText::new("Undo")
                                        .font(ui_semibold(13.0))
                                        .color(FOCUS_RING),
                                )
                                .fill(RAISED)
                                .stroke(Stroke::new(1.0, HAIRLINE_STRONG)),
                            )
                            .on_hover_text(hover);
                        if let Some(z) = zone.as_deref_mut() {
                            z.register_enabled(button.id, !banner.busy);
                        }
                        if button.clicked() {
                            commands.push(CouchCommand::UndoLoad);
                        }
                    }
                    if banner.can_redo {
                        let hover = if redo_depth == 1 {
                            "Step forward to the undone state (1 redo step available)".to_owned()
                        } else {
                            format!(
                                "Step forward one undone state ({redo_depth} redo steps available)"
                            )
                        };
                        let button = ui
                            .add_enabled(
                                !banner.busy,
                                egui::Button::new(
                                    RichText::new("Redo")
                                        .font(ui_semibold(13.0))
                                        .color(TEXT),
                                )
                                .fill(RAISED)
                                .stroke(Stroke::new(1.0, HAIRLINE)),
                            )
                            .on_hover_text(hover);
                        if let Some(z) = zone {
                            z.register_enabled(button.id, !banner.busy);
                        }
                        if button.clicked() {
                            commands.push(CouchCommand::RedoLoad);
                        }
                    }
                    if banner.busy {
                        ui.spinner();
                    }
                },
            );
        });
}

#[allow(clippy::too_many_arguments)]
fn draw_slot_card(
    ui: &mut Ui,
    slot: StateSlot,
    active: bool,
    transition_busy: bool,
    card: SlotCardState<'_>,
    unloadable_reason: Option<UnloadableReason>,
    bindings: SaveStateBindings<'_>,
    show_keyboard_hotkeys: bool,
    cached_tex: &mut Option<(u64, egui::TextureHandle)>,
    uploads: &mut u64,
    mut zone: Option<&mut FocusZone>,
    commands: &mut Vec<CouchCommand>,
) {
    let thumb = match card {
        SlotCardState::Filled { thumbnail, .. } | SlotCardState::Loading { thumbnail, .. } => {
            thumbnail
        }
        SlotCardState::Empty | SlotCardState::Unavailable { .. } => None,
    };
    let tex_name = format!("fn64-save-slot-{}", slot.label());
    let thumb_id = sync_texture(ui.ctx(), cached_tex, &tex_name, thumb, uploads);

    let stroke = if active {
        Stroke::new(2.0, FOCUS_RING)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };

    ui.push_id(("fn64-save-card", slot.index()), |ui| {
        egui::Frame::new()
            .fill(if active { SURFACE_ELEVATED } else { SURFACE })
            .stroke(stroke)
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let title = format!("Slot {}", slot.label());
                    let title_color = if active { FOCUS_RING } else { TEXT };
                    let pick = ui.add(
                        egui::Button::new(
                            RichText::new(title)
                                .font(ui_semibold(13.0))
                                .color(title_color),
                        )
                        .frame(false),
                    );
                    if let Some(z) = zone.as_deref_mut() {
                        z.register(pick.id);
                    }
                    if pick.clicked() && !active {
                        commands.push(CouchCommand::SelectStateSlot(slot));
                    }
                    if active && show_keyboard_hotkeys {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let badge = format_bindings_badge(bindings);
                            ui.label(
                                RichText::new(badge)
                                    .font(mono_medium(11.0))
                                    .color(TEXT_MUTED),
                            );
                        });
                    }
                });
                ui.add_space(6.0);
                let thumb_size = card_thumb_size(ui.available_width());
                ui.horizontal(|ui| {
                    let (placeholder, dimmed) = match card {
                        SlotCardState::Empty => ("Empty", false),
                        SlotCardState::Filled { .. } => ("No preview", false),
                        SlotCardState::Loading { status, .. } => (status, true),
                        SlotCardState::Unavailable { .. } => ("Unavailable", true),
                    };
                    paint_thumbnail_box(ui, thumb_size, thumb_id, placeholder, dimmed);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        match card {
                            SlotCardState::Empty => {
                                ui.label(RichText::new("Empty").color(TEXT_MUTED));
                                slot_actions_with_focus(
                                    ui,
                                    slot,
                                    PrimaryAction::Save,
                                    true,
                                    false,
                                    bindings,
                                    zone.as_deref_mut(),
                                    commands,
                                );
                            }
                            SlotCardState::Filled {
                                relative_time,
                                absolute_time,
                                play_time,
                                loadable,
                                ..
                            } => {
                                ui.label(
                                    RichText::new(relative_time)
                                        .font(ui_medium(13.0))
                                        .color(TEXT),
                                )
                                .on_hover_text(absolute_time);
                                if let Some(pt) = play_time {
                                    ui.label(
                                        RichText::new(format!("Play {pt}"))
                                            .font(mono_medium(11.5))
                                            .color(TEXT_MUTED),
                                    );
                                }
                                if !loadable {
                                    ui.label(
                                        RichText::new(unloadable_note(unloadable_reason))
                                            .font(ui_regular(11.5))
                                            .color(BUILDING),
                                    );
                                }
                                let primary = if loadable {
                                    PrimaryAction::Load
                                } else {
                                    PrimaryAction::None
                                };
                                slot_actions_with_focus(
                                    ui,
                                    slot,
                                    primary,
                                    true,
                                    !transition_busy,
                                    bindings,
                                    zone.as_deref_mut(),
                                    commands,
                                );
                            }
                            SlotCardState::Loading { status, .. } => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new(status)
                                            .font(ui_medium(12.5))
                                            .color(TEXT_SECONDARY),
                                    );
                                });
                                slot_actions_with_focus(
                                    ui,
                                    slot,
                                    PrimaryAction::None,
                                    false,
                                    false,
                                    bindings,
                                    zone.as_deref_mut(),
                                    commands,
                                );
                            }
                            SlotCardState::Unavailable { reason } => {
                                ui.label(
                                    RichText::new("Unavailable")
                                        .font(ui_semibold(12.5))
                                        .color(TEXT_MUTED),
                                );
                                ui.label(
                                    RichText::new(reason)
                                        .font(ui_regular(11.5))
                                        .color(TEXT_MUTED),
                                );
                                slot_actions_with_focus(
                                    ui,
                                    slot,
                                    PrimaryAction::None,
                                    false,
                                    false,
                                    bindings,
                                    zone,
                                    commands,
                                );
                            }
                        }
                    });
                });
            });
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrimaryAction {
    None,
    Save,
    Load,
}

#[allow(dead_code)]
fn slot_actions(
    ui: &mut Ui,
    slot: StateSlot,
    primary: PrimaryAction,
    can_save: bool,
    can_load: bool,
    bindings: SaveStateBindings<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    slot_actions_with_focus(
        ui,
        slot,
        primary,
        can_save,
        can_load,
        bindings,
        None,
        commands,
    );
}

#[allow(clippy::too_many_arguments)]
fn slot_actions_with_focus(
    ui: &mut Ui,
    slot: StateSlot,
    primary: PrimaryAction,
    can_save: bool,
    can_load: bool,
    bindings: SaveStateBindings<'_>,
    mut zone: Option<&mut FocusZone>,
    commands: &mut Vec<CouchCommand>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().button_padding = Vec2::new(10.0, 4.0);
        let save = ui
            .add_enabled_ui(can_save, |ui| {
                if primary == PrimaryAction::Save {
                    primary_button(ui, "Save")
                } else {
                    secondary_button(ui, "Save")
                }
            })
            .inner;
        if let Some(z) = zone.as_deref_mut() {
            z.register_enabled(save.id, can_save);
        }
        if save.on_hover_text(save_hotkey_tooltip(bindings)).clicked() {
            commands.push(CouchCommand::SaveState(slot));
        }
        let load = ui
            .add_enabled_ui(can_load, |ui| {
                if primary == PrimaryAction::Load {
                    primary_button(ui, "Load")
                } else {
                    secondary_button(ui, "Load")
                }
            })
            .inner;
        if let Some(z) = zone {
            z.register_enabled(load.id, can_load);
        }
        if load.on_hover_text(load_hotkey_tooltip(bindings)).clicked() {
            commands.push(CouchCommand::LoadState(slot));
        }
    });
}

fn card_thumb_size(available_width: f32) -> Vec2 {
    let max_w = THUMBNAIL_WIDTH as f32;
    let width = max_w.min((available_width * 0.48).max(96.0));
    let height = width * (THUMBNAIL_HEIGHT as f32 / THUMBNAIL_WIDTH as f32);
    Vec2::new(width, height)
}

fn paint_thumbnail_box(
    ui: &mut Ui,
    size: Vec2,
    texture: Option<egui::TextureId>,
    placeholder: &str,
    dimmed: bool,
) -> Rect {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let radius = CornerRadius::same(6);
    ui.painter().rect_filled(rect, radius, CANVAS);
    if let Some(tex_id) = texture {
        let tint = if dimmed {
            Color32::from_rgba_unmultiplied(160, 160, 160, 200)
        } else {
            Color32::WHITE
        };
        ui.painter().image(
            tex_id,
            rect,
            Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            tint,
        );
    } else {
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            placeholder,
            ui_regular(11.5),
            TEXT_MUTED,
        );
    }
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, HAIRLINE),
        StrokeKind::Inside,
    );
    rect
}

fn sync_texture(
    ctx: &egui::Context,
    cache: &mut Option<(u64, egui::TextureHandle)>,
    name: &str,
    thumb: Option<ThumbnailImage<'_>>,
    uploads: &mut u64,
) -> Option<egui::TextureId> {
    let Some(thumb) = thumb else {
        *cache = None;
        return None;
    };
    let expected = (thumb.width as usize)
        .checked_mul(thumb.height as usize)?
        .checked_mul(4)?;
    if thumb.width == 0 || thumb.height == 0 || thumb.rgba.len() != expected {
        return None;
    }
    if let Some((cached_id, handle)) = cache.as_ref() {
        if *cached_id == thumb.id {
            return Some(handle.id());
        }
    }
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [thumb.width as usize, thumb.height as usize],
        thumb.rgba,
    );
    *uploads += 1;
    if let Some((cached_id, handle)) = cache.as_mut() {
        handle.set(image, egui::TextureOptions::LINEAR);
        *cached_id = thumb.id;
        return Some(handle.id());
    }
    let handle = ctx.load_texture(name, image, egui::TextureOptions::LINEAR);
    let id = handle.id();
    *cache = Some((thumb.id, handle));
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::couch::focus::{FocusDirection, FocusGraph};
    use crate::couch::model::InputGlyphSet;

    const THUMB_BYTES: usize = (THUMBNAIL_WIDTH as usize) * (THUMBNAIL_HEIGHT as usize) * 4;

    fn collect_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Pos2)> {
        fn visit(shape: &egui::Shape, out: &mut Vec<(String, Pos2)>) {
            match shape {
                egui::Shape::Text(t) => {
                    out.push((t.galley.text().to_owned(), t.visual_bounding_rect().center()));
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            visit(&clipped.shape, &mut out);
        }
        out
    }

    fn base_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(460.0, 1400.0))),
            ..Default::default()
        }
    }

    fn click_input(pos: Pos2, pressed: bool) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(460.0, 1400.0))),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        }
    }

    fn collect_switch_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<Rect> {
        fn visit(shape: &egui::Shape, out: &mut Vec<Rect>) {
            match shape {
                egui::Shape::Rect(r) => {
                    let s = r.rect.size();
                    if (32.0..=36.0).contains(&s.x) && (16.0..=20.0).contains(&s.y) {
                        out.push(r.rect);
                    }
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            visit(&clipped.shape, &mut out);
        }
        out
    }

    struct ManagerRun {
        commands: Vec<CouchCommand>,
        zone: FocusZone,
        texts: Vec<(String, Pos2)>,
        switches: Vec<Rect>,
    }

    fn run_manager(
        ctx: &egui::Context,
        input: egui::RawInput,
        snapshot: &GameSnapshot<'_>,
        state: &mut SaveCardsState,
    ) -> ManagerRun {
        let mut commands = Vec::new();
        let mut zone = FocusZone::new(FocusZoneId::SAVES);
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.set_max_width(400.0);
                draw_saves_manager_from_snapshot(ui, snapshot, state, &mut zone, &mut commands);
            });
        });
        output.textures_delta.clear();
        let texts = collect_texts(&output.shapes);
        let switches = collect_switch_rects(&output.shapes);
        ManagerRun {
            commands,
            zone,
            texts,
            switches,
        }
    }

    #[test]
    fn saves_manager_renders_pinned_auto_save_manual_slots_undo_and_registers_focus_zone() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let mut cards_state = SaveCardsState::default();
        let auto_rgba = [0xAA_u8; THUMB_BYTES];
        let slot1_rgba = [0x55_u8; THUMB_BYTES];

        let snapshot = GameSnapshot {
            auto_save_enabled: true,
            auto_save_card: Some(SlotCardState::Filled {
                thumbnail: Some(ThumbnailImage {
                    id: 10,
                    width: THUMBNAIL_WIDTH,
                    height: THUMBNAIL_HEIGHT,
                    rgba: &auto_rgba,
                }),
                relative_time: "2 min ago",
                absolute_time: "2026-12-31 23:55:00 UTC",
                play_time: Some("14m 22s"),
                loadable: true,
            }),
            save_states: Some(SaveStates {
                availability: SaveStatesAvailability::Available,
                active: StateSlot::One,
                cards: [
                    SlotCardState::Filled {
                        thumbnail: Some(ThumbnailImage {
                            id: 11,
                            width: THUMBNAIL_WIDTH,
                            height: THUMBNAIL_HEIGHT,
                            rgba: &slot1_rgba,
                        }),
                        relative_time: "4 min ago",
                        absolute_time: "2026-12-31 23:53:00 UTC",
                        play_time: Some("14m 05s"),
                        loadable: true,
                    },
                    SlotCardState::Empty,
                    SlotCardState::Empty,
                    SlotCardState::Empty,
                ],
                undo_banner: Some(UndoBanner {
                    label: "Loaded slot 1",
                    can_undo: true,
                    can_redo: false,
                    busy: false,
                }),
                undo_depth: 1,
                redo_depth: 0,
                ..SaveStates::default()
            }),
            glyph_set: InputGlyphSet::KeyboardMouse,
            ..GameSnapshot::default()
        };

        let ManagerRun {
            zone,
            texts,
            switches,
            ..
        } = run_manager(&ctx, base_input(), &snapshot, &mut cards_state);
        assert_eq!(cards_state.texture_uploads(), 2, "auto-save + slot 1 uploaded once");
        // Second frame caches both textures with zero extra uploads.
        let _ = run_manager(&ctx, base_input(), &snapshot, &mut cards_state);
        assert_eq!(cards_state.texture_uploads(), 2);

        let has = |needle: &str| texts.iter().any(|(t, _)| t == needle);
        assert!(has("Auto-Save"));
        assert!(has("AUTO-SAVE"));
        assert!(has("AUTO"));
        assert!(has("Load Auto-Save"));
        assert!(has("Auto-save every 5 min & on exit"));
        assert!(has("MANUAL SLOTS"));
        assert!(has("Slot 1"));
        assert!(has("Slot 4"));
        assert!(has("Loaded slot 1"));
        assert!(has("Undo"));
        // Single-device-pure keyboard footer hints.
        assert!(has("Arrows"));
        assert!(has("Enter"));
        assert!(has("F12"));
        assert!(!has("D-Pad"), "keyboard view must not mix gamepad glyphs");

        // FocusZone contains enabled controls and FocusGraph traverses cleanly.
        assert!(zone.enabled_controls().count() >= 10);
        let mut graph = FocusGraph::new();
        graph.register_zone(zone);
        let first = graph.ensure_valid_focus().expect("first focusable control");
        let second = graph.navigate(FocusDirection::Down).expect("second control");
        assert_ne!(first, second);

        // Clicking "Load Auto-Save" emits CouchCommand::LoadAutoSave.
        let load_auto_pos = texts.iter().find(|(t, _)| t == "Load Auto-Save").unwrap().1;
        let _ = run_manager(&ctx, click_input(load_auto_pos, true), &snapshot, &mut cards_state);
        let cmds =
            run_manager(&ctx, click_input(load_auto_pos, false), &snapshot, &mut cards_state)
                .commands;
        assert_eq!(cmds, vec![CouchCommand::LoadAutoSave]);

        // Clicking the Auto-Save toggle emits CouchCommand::SetAutoSaveEnabled(false).
        let toggle_row_y = texts
            .iter()
            .find(|(t, _)| t == "Auto-save every 5 min & on exit")
            .unwrap()
            .1
            .y;
        let toggle_pos = switches
            .iter()
            .min_by(|a, b| {
                (a.center().y - toggle_row_y)
                    .abs()
                    .total_cmp(&(b.center().y - toggle_row_y).abs())
            })
            .expect("painted auto-save toggle pill")
            .center();
        let _ = run_manager(&ctx, click_input(toggle_pos, true), &snapshot, &mut cards_state);
        let cmds =
            run_manager(&ctx, click_input(toggle_pos, false), &snapshot, &mut cards_state).commands;
        assert_eq!(cmds, vec![CouchCommand::SetAutoSaveEnabled(false)]);

        // Clicking Undo emits CouchCommand::UndoLoad.
        let undo_pos = texts.iter().find(|(t, _)| t == "Undo").unwrap().1;
        let _ = run_manager(&ctx, click_input(undo_pos, true), &snapshot, &mut cards_state);
        let cmds =
            run_manager(&ctx, click_input(undo_pos, false), &snapshot, &mut cards_state).commands;
        assert_eq!(cmds, vec![CouchCommand::UndoLoad]);
    }

    #[test]
    fn saves_manager_disables_auto_save_in_online_match_and_keeps_gamepad_glyphs_pure() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let mut cards_state = SaveCardsState::default();

        let snapshot = GameSnapshot {
            in_match: true,
            auto_save_enabled: true,
            auto_save_card: Some(SlotCardState::Filled {
                thumbnail: None,
                relative_time: "2 min ago",
                absolute_time: "2026-12-31 23:55:00 UTC",
                play_time: Some("14m 22s"),
                loadable: true,
            }),
            save_states: Some(SaveStates {
                availability: SaveStatesAvailability::Available,
                active: StateSlot::One,
                bindings: SaveStateBindings {
                    save_key: Some("F5"),
                    load_key: Some("F9"),
                    note: None,
                },
                cards: [SlotCardState::Empty; 4],
                ..SaveStates::default()
            }),
            glyph_set: InputGlyphSet::ClassicSixButton,
            ..GameSnapshot::default()
        };

        let ManagerRun {
            texts, switches, ..
        } = run_manager(&ctx, base_input(), &snapshot, &mut cards_state);
        assert!(texts
            .iter()
            .any(|(t, _)| t == "Auto-save is disabled during online matches."));
        // Single-device-pure ClassicSixButton footer hints (vector glyphs + action labels, zero keyboard caps).
        assert_eq!(
            InputGlyphSet::ClassicSixButton.cap_label(UiAction::Navigate),
            "D-Pad"
        );
        assert_eq!(
            InputGlyphSet::ClassicSixButton.cap_label(UiAction::Screenshot),
            "Capture"
        );
        assert!(texts.iter().any(|(t, _)| t == "Slot"));
        assert!(texts.iter().any(|(t, _)| t == "Capture"));
        assert!(!texts.iter().any(|(t, _)| t == "F12"));
        assert!(!texts.iter().any(|(t, _)| t == "Arrows"));
        assert!(
            !texts.iter().any(|(t, _)| t.contains("F5") || t.contains("F9")),
            "gamepad glyph mode must omit F5/F9 keyboard hotkey hints on slot cards: {texts:?}"
        );

        // Neither Load Auto-Save nor the toggle may emit commands during a match.
        let load_auto_pos = texts.iter().find(|(t, _)| t == "Load Auto-Save").unwrap().1;
        let _ = run_manager(&ctx, click_input(load_auto_pos, true), &snapshot, &mut cards_state);
        let cmds =
            run_manager(&ctx, click_input(load_auto_pos, false), &snapshot, &mut cards_state)
                .commands;
        assert!(cmds.is_empty());

        let toggle_row_y = texts
            .iter()
            .find(|(t, _)| t == "Auto-save every 5 min & on exit")
            .unwrap()
            .1
            .y;
        let toggle_pos = switches
            .iter()
            .min_by(|a, b| {
                (a.center().y - toggle_row_y)
                    .abs()
                    .total_cmp(&(b.center().y - toggle_row_y).abs())
            })
            .expect("painted disabled auto-save toggle pill")
            .center();
        let _ = run_manager(&ctx, click_input(toggle_pos, true), &snapshot, &mut cards_state);
        let cmds =
            run_manager(&ctx, click_input(toggle_pos, false), &snapshot, &mut cards_state).commands;
        assert!(cmds.is_empty());
    }

    #[test]
    fn docked_saves_tab_hides_keyboard_hotkeys_in_gamepad_mode_and_shows_them_on_keyboard() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let states = SaveStates {
            availability: SaveStatesAvailability::Available,
            active: StateSlot::One,
            bindings: SaveStateBindings {
                save_key: Some("F5"),
                load_key: Some("F9"),
                note: None,
            },
            cards: [SlotCardState::Empty; 4],
            ..SaveStates::default()
        };

        let render_texts = |glyph_set: InputGlyphSet| -> Vec<String> {
            let mut cards_state = SaveCardsState::default();
            let mut commands = Vec::new();
            let mut out = ctx.run_ui(base_input(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_saves_tab(ui, Some(&states), glyph_set, &mut cards_state, &mut commands);
                });
            });
            out.textures_delta.clear();
            let mut texts = Vec::new();
            for clipped in &out.shapes {
                let mut stack = vec![&clipped.shape];
                while let Some(shape) = stack.pop() {
                    match shape {
                        egui::epaint::Shape::Text(t) => texts.push(t.galley.text().to_owned()),
                        egui::epaint::Shape::Vec(v) => stack.extend(v.iter()),
                        _ => {}
                    }
                }
            }
            texts
        };

        let kb_texts = render_texts(InputGlyphSet::KeyboardMouse);
        assert!(
            kb_texts.iter().any(|t| t == "F5 / F9"),
            "keyboard mode must show F5 / F9 badge: {kb_texts:?}"
        );
        assert!(
            kb_texts.iter().any(|t| t == "F5 Save / F9 Load"),
            "keyboard mode must show bindings summary: {kb_texts:?}"
        );

        for pad_set in [
            InputGlyphSet::StandardAbxy,
            InputGlyphSet::ShapeButtons,
            InputGlyphSet::ClassicSixButton,
        ] {
            let pad_texts = render_texts(pad_set);
            assert!(
                !pad_texts.iter().any(|t| t.contains("F5") || t.contains("F9")),
                "docked Saves tab in {pad_set:?} mode must omit F5/F9 hints: {pad_texts:?}"
            );
        }
    }
}

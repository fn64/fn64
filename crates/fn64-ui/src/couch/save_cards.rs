//! Save-state slot cards, live "now" preview, and one-click Undo Load banner
//! inside the Couch Drawer's Saves tab.

use egui::{Align2, Color32, CornerRadius, FontId, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::model::{CouchCommand, StateSlot};
use super::save_model::{
    SaveStateBindings, SaveStates, SaveStatesAvailability, SlotCardState, ThumbnailImage,
    UndoBanner, THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH,
};
use super::theme::{AMBER, CANVAS, EMERALD, HAIRLINE, SURFACE, TEXT, TEXT_MUTED};
use super::widgets::{card_frame, primary_button};

const DEFAULT_UNAVAILABLE_REASON: &str = "Save states are not available in this session.";

#[derive(Default)]
pub(super) struct SaveCardsState {
    live_texture: Option<(u64, egui::TextureHandle)>,
    slot_textures: [Option<(u64, egui::TextureHandle)>; 4],
    texture_uploads: u64,
}

impl std::fmt::Debug for SaveCardsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveCardsState")
            .field("live_id", &self.live_texture.as_ref().map(|(id, _)| *id))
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

fn format_bindings_summary(bindings: SaveStateBindings<'_>) -> String {
    match (bindings.save_key, bindings.load_key) {
        (Some(save), Some(load)) => format!("{save} Save · {load} Load"),
        (Some(save), None) => format!("{save} Save · Load unbound"),
        (None, Some(load)) => format!("Save unbound · {load} Load"),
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

/// Compact active save-state summary card shown inside the Couch tab so the
/// active slot, its thumbnail, actual hotkeys, and restriction state stay
/// visible without leaving the default drawer view. Never uploads `live_preview`.
/// Returns `true` when the player clicked to jump to the full Saves tab.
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
                ui.label(
                    RichText::new("Save states unavailable")
                        .small()
                        .strong()
                        .color(AMBER),
                );
                ui.label(RichText::new(reason).small().color(TEXT_MUTED));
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
                            .small()
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    ui.label(
                        RichText::new(format!("Slot {}", slot.label()))
                            .small()
                            .strong()
                            .color(AMBER),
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
                                ui.label(RichText::new("Empty").small().color(TEXT_MUTED));
                            }
                            SlotCardState::Filled {
                                relative_time,
                                absolute_time,
                                ..
                            } => {
                                ui.label(RichText::new(relative_time).small().color(TEXT))
                                    .on_hover_text(absolute_time);
                            }
                            SlotCardState::Loading { status, .. } => {
                                ui.label(RichText::new(status).small().color(AMBER));
                            }
                            SlotCardState::Unavailable { reason } => {
                                ui.label(
                                    RichText::new("Unavailable")
                                        .small()
                                        .strong()
                                        .color(AMBER),
                                );
                                ui.label(RichText::new(reason).small().color(TEXT_MUTED));
                            }
                        }
                        ui.label(
                            RichText::new(format_bindings_summary(states.bindings))
                                .small()
                                .color(TEXT_MUTED),
                        );
                        if let Some(note) = states.bindings.note {
                            ui.label(RichText::new(note).small().color(AMBER));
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

pub(super) fn draw_saves_tab(
    ui: &mut Ui,
    states: Option<&SaveStates<'_>>,
    state: &mut SaveCardsState,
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

    draw_now_preview(ui, states, state);
    if let Some(banner) = states.undo_banner {
        ui.add_space(8.0);
        draw_undo_banner(ui, banner, states.undo_depth, states.redo_depth, commands);
    }
    if let Some(note) = states.history_note {
        ui.add_space(8.0);
        ui.label(RichText::new(note).small().color(TEXT_MUTED));
    }
    ui.add_space(10.0);
    ui.label(RichText::new("SAVE SLOTS").small().strong().color(TEXT_MUTED));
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
            states.bindings,
            &mut state.slot_textures[index],
            &mut state.texture_uploads,
            commands,
        );
        ui.add_space(8.0);
    }
}

fn draw_unavailable_banner(ui: &mut Ui, reason: &str) {
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new("Save states unavailable").strong().color(AMBER));
        ui.add_space(4.0);
        ui.label(RichText::new(reason).color(TEXT_MUTED));
    });
}

fn draw_now_preview(ui: &mut Ui, states: &SaveStates<'_>, state: &mut SaveCardsState) {
    let thumb_id = sync_texture(
        ui.ctx(),
        &mut state.live_texture,
        "fn64-save-now-preview",
        states.live_preview,
        &mut state.texture_uploads,
    );

    card_frame().inner_margin(egui::Margin::same(10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(RichText::new("NOW").small().strong().color(EMERALD));
            if let Some(play_time) = states.live_play_time {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(play_time).small().monospace().color(TEXT_MUTED));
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
                        .strong()
                        .color(TEXT),
                );
                ui.label(RichText::new("Live preview").small().color(TEXT_MUTED));
                ui.label(
                    RichText::new(format_bindings_summary(states.bindings))
                        .small()
                        .color(TEXT_MUTED),
                );
                if let Some(note) = states.bindings.note {
                    ui.label(RichText::new(note).small().color(AMBER));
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
    commands: &mut Vec<CouchCommand>,
) {
    egui::Frame::new()
        .fill(AMBER.gamma_multiply(0.10))
        .stroke(Stroke::new(1.0, AMBER))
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
                    ui.label(RichText::new(banner.label).strong().color(TEXT));
                    if banner.can_undo {
                        let hover = if undo_depth == 1 {
                            "Step back to the previous state (1 undo step available)".to_owned()
                        } else {
                            format!("Step back one state ({undo_depth} undo steps available)")
                        };
                        let button = ui
                            .add_enabled(
                                !banner.busy,
                                egui::Button::new(RichText::new("Undo").strong().color(AMBER)),
                            )
                            .on_hover_text(hover);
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
                                egui::Button::new(RichText::new("Redo").strong().color(TEXT)),
                            )
                            .on_hover_text(hover);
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
    bindings: SaveStateBindings<'_>,
    cached_tex: &mut Option<(u64, egui::TextureHandle)>,
    uploads: &mut u64,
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
        Stroke::new(1.5, AMBER)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };

    ui.push_id(("fn64-save-card", slot.index()), |ui| {
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let title = format!("Slot {}", slot.label());
                    let title_color = if active { AMBER } else { TEXT };
                    let pick = ui.add(
                        egui::Button::new(RichText::new(title).strong().color(title_color))
                            .frame(false),
                    );
                    if pick.clicked() && !active {
                        commands.push(CouchCommand::SelectStateSlot(slot));
                    }
                    if active {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let badge = format_bindings_badge(bindings);
                            let color = if bindings.save_key.is_some() || bindings.load_key.is_some()
                            {
                                AMBER
                            } else {
                                TEXT_MUTED
                            };
                            ui.label(RichText::new(badge).small().color(color));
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
                                slot_actions(
                                    ui,
                                    slot,
                                    PrimaryAction::Save,
                                    true,
                                    false,
                                    bindings,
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
                                ui.label(RichText::new(relative_time).color(TEXT))
                                    .on_hover_text(absolute_time);
                                if let Some(pt) = play_time {
                                    ui.label(
                                        RichText::new(format!("Play {pt}"))
                                            .small()
                                            .monospace()
                                            .color(TEXT_MUTED),
                                    );
                                }
                                let primary = if loadable {
                                    PrimaryAction::Load
                                } else {
                                    PrimaryAction::None
                                };
                                slot_actions(
                                    ui,
                                    slot,
                                    primary,
                                    true,
                                    !transition_busy,
                                    bindings,
                                    commands,
                                );
                            }
                            SlotCardState::Loading { status, .. } => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(RichText::new(status).color(AMBER));
                                });
                                slot_actions(
                                    ui,
                                    slot,
                                    PrimaryAction::None,
                                    false,
                                    false,
                                    bindings,
                                    commands,
                                );
                            }
                            SlotCardState::Unavailable { reason } => {
                                ui.label(RichText::new("Unavailable").strong().color(TEXT_MUTED));
                                ui.label(RichText::new(reason).small().color(TEXT_MUTED));
                                slot_actions(
                                    ui,
                                    slot,
                                    PrimaryAction::None,
                                    false,
                                    false,
                                    bindings,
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

fn slot_actions(
    ui: &mut Ui,
    slot: StateSlot,
    primary: PrimaryAction,
    can_save: bool,
    can_load: bool,
    bindings: SaveStateBindings<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().button_padding = Vec2::new(10.0, 4.0);
        let save = ui
            .add_enabled_ui(can_save, |ui| {
                if primary == PrimaryAction::Save {
                    primary_button(ui, "Save")
                } else {
                    ui.button("Save")
                }
            })
            .inner;
        if save.on_hover_text(save_hotkey_tooltip(bindings)).clicked() {
            commands.push(CouchCommand::SaveState(slot));
        }
        let load = ui
            .add_enabled_ui(can_load, |ui| {
                if primary == PrimaryAction::Load {
                    primary_button(ui, "Load")
                } else {
                    ui.button("Load")
                }
            })
            .inner;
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
) {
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
            FontId::proportional(11.5),
            TEXT_MUTED,
        );
    }
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, HAIRLINE),
        StrokeKind::Inside,
    );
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

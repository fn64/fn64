//! Comp B + Comp C Hybrid Console Split Inspector.
//!
//! Renders the flagship modern Controls UX shared across the Desktop Settings
//! Overlay (`Tab::Input`) and Couch UI (`Controls` full-screen inspector):
//! - Top bar: `All Games (Default)` vs `This Game` scope toggle + Visual Bridge toggle
//! - Left rail: P1–P4 port switcher, Device + Pad/Keys + Controller Profile selector
//!   (`Auto`/`Manual`), Built-in & Custom Presets (`+ Save Preset`, `Duplicate`,
//!   `Rename`, `Delete`, `Reset to Default`), live Octagonal Stick Gate (`0.85` notch +
//!   deadzone slider + calibration), and Pak & Haptics (`Rumble Pak` / `Mem Pak` / `None`
//!   + `Test Rumble`).
//! - Right pane: Comp C Live Dual-Controller Visual Bridge + grouped 10-foot
//!   binding cards (`Face & Triggers`, `Yellow C-Buttons`, `Analog Stick & D-Pad`)
//!   with N64 colored badges, physical profile glyphs, conflict warning badges,
//!   and instant interactive rebind (`Press button...` with Cancel / Clear).
//! - Bottom action legend bar (device-pure glyphs + active scope indicator).

use egui::{
    Align2, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Shape, Stroke, StrokeKind, Ui, Vec2,
};

use super::bridge::draw_dual_controller_bridge;
use super::glyphs::{
    paint_keycap_pill, paint_legend_item, paint_n64_button_badge, paint_physical_button_badge,
    paint_pill_text, paint_slate_summary_badge, paint_status_chip, StatusChipTone,
};
use super::model::{
    BindingRowData, BuiltInPreset, ConflictMap, ControlScope, ControllerProfile, ControlsAction,
    ControlsInspectorSnapshot, ControlsInspectorState, InputEditMode, PresetEditorMode,
};
use crate::couch::focus::FocusZone;
use crate::couch::model::P1AccessoryChoice;
use crate::couch::theme::{
    mono_medium, mono_semibold, ui_medium, ui_regular, ui_semibold, ALERT, BUILDING, CANVAS,
    FOCUS_RING, HAIRLINE, HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT,
    TEXT_MUTED, TEXT_SECONDARY,
};
use crate::couch::widgets::paint_focus_ring_with_radius;
use crate::input_visualizer::{N64_OCTAGON_DIAGONAL_RATIO, N64_STICK_VISUAL_SCALE};
use crate::model::{apply_deadzone_f, BindTarget, Capture, N64Button, StickCalibration, StickDir};

/// Presentation mode controlling whether the inspector draws its own header/footer
/// (full-screen Couch Controls view) or embeds seamlessly inside the Settings Overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlsInspectorMode {
    /// Embedded inside `Overlay`'s `Tab::Input` modal window.
    OverlayTab,
    /// Full-screen 10-foot Couch UI Controls screen.
    CouchScreen,
}

const FACE_AND_TRIGGERS: [N64Button; 6] = [
    N64Button::A,
    N64Button::B,
    N64Button::Start,
    N64Button::Z,
    N64Button::L,
    N64Button::R,
];

const YELLOW_C_BUTTONS: [N64Button; 4] = [
    N64Button::CUp,
    N64Button::CDown,
    N64Button::CLeft,
    N64Button::CRight,
];

const DPAD_BUTTONS: [N64Button; 4] = [
    N64Button::DUp,
    N64Button::DDown,
    N64Button::DLeft,
    N64Button::DRight,
];

const CARD_BG: Color32 = Color32::from_rgb(0x11, 0x14, 0x1D);
const CARD_BG_HOVER: Color32 = Color32::from_rgb(0x17, 0x1C, 0x28);
const ROW_BG: Color32 = Color32::from_rgb(0x12, 0x16, 0x20);
const ROW_BG_HOVER: Color32 = Color32::from_rgb(0x1A, 0x20, 0x2E);

/// Render the full Comp B + Comp C Hybrid Controls Inspector.
#[allow(clippy::too_many_arguments)]
pub fn draw_controls_inspector(
    ui: &mut Ui,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    capture: &mut Option<Capture>,
    mode: ControlsInspectorMode,
    max_body_height: Option<f32>,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let port = snapshot.active_port();
    state.sync_default_edit_mode(port.connected);

    let conflicts = ConflictMap::compute(&snapshot.bindings, state.edit_mode);
    let avail_w = ui.available_width();
    let split_layout = avail_w >= 760.0;

    // 1. Top Scope & Visual Bridge Control Strip
    draw_scope_header(ui, snapshot, state, &conflicts, zone.as_deref_mut(), actions);
    ui.add_space(7.0);

    // 2. Main Body (Comp B Split Inspector: Left Rail + Right Pane with Comp C Visual Bridge)
    let mut render_body = |ui: &mut Ui, zone: &mut Option<&mut FocusZone>| {
        let body_w = (ui.available_width() - 10.0).max(320.0);
        if split_layout {
            let rail_w = (body_w * 0.31).clamp(320.0, 360.0);
            let gap = 14.0;
            let right_w = (body_w - rail_w - gap).max(380.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(
                    Vec2::new(rail_w, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(rail_w);
                        ui.set_max_width(rail_w);
                        draw_left_rail(ui, rail_w, snapshot, state, zone.as_deref_mut(), actions);
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(right_w, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(right_w);
                        ui.set_max_width(right_w);
                        draw_right_pane(
                            ui,
                            right_w,
                            snapshot,
                            state,
                            &conflicts,
                            capture,
                            right_w < 540.0,
                            zone.as_deref_mut(),
                            actions,
                        );
                    },
                );
            });
        } else {
            draw_left_rail(ui, body_w, snapshot, state, zone.as_deref_mut(), actions);
            ui.add_space(10.0);
            draw_right_pane(
                ui,
                body_w,
                snapshot,
                state,
                &conflicts,
                capture,
                true,
                zone.as_deref_mut(),
                actions,
            );
        }
    };

    if let Some(max_h) = max_body_height {
        egui::ScrollArea::vertical()
            .id_salt(("fn64-controls-inspector-scroll", mode))
            .max_height((max_h - 86.0).max(160.0))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                render_body(ui, &mut zone);
            });
    } else {
        render_body(ui, &mut zone);
    }

    if let Some(notice) = snapshot.status_notice {
        ui.add_space(6.0);
        ui.label(RichText::new(notice).font(ui_medium(12.0)).color(BUILDING));
    }

    // 3. Bottom Action Legend Bar
    ui.add_space(7.0);
    draw_action_legend_bar(ui, snapshot, state, *capture);
}

fn draw_scope_header(
    ui: &mut Ui,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    conflicts: &ConflictMap,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;

        // Scope Toggle Segmented Pill (`All Games (Default)` vs `This Game · <Title>`)
        egui::Frame::new()
            .fill(CARD_BG)
            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(egui::Margin::same(3))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let global_active = snapshot.scope == ControlScope::Global;
                    let global_resp = scope_pill_button(
                        ui,
                        "All Games (Default)",
                        global_active,
                        false,
                        true,
                    );
                    if let Some(z) = zone.as_deref_mut() {
                        z.register_with_rect(global_resp.id, global_resp.rect);
                    }
                    if global_resp.clicked() && !global_active {
                        actions.push(ControlsAction::SetScope(ControlScope::Global));
                    }

                    let per_game_active = snapshot.scope == ControlScope::PerGame;
                    let game_label = match snapshot.game_title {
                        Some(title) if !title.is_empty() => format!("This Game · {title}"),
                        _ => "This Game".to_owned(),
                    };
                    let game_resp = scope_pill_button(
                        ui,
                        &game_label,
                        per_game_active,
                        snapshot.has_game_override,
                        snapshot.can_use_per_game,
                    );
                    if let Some(z) = zone.as_deref_mut() {
                        z.register_enabled_with_rect(
                            game_resp.id,
                            snapshot.can_use_per_game,
                            game_resp.rect,
                        );
                    }
                    if game_resp.clicked() && snapshot.can_use_per_game && !per_game_active {
                        actions.push(ControlsAction::SetScope(ControlScope::PerGame));
                    }
                });
            });

        if conflicts.has_any() {
            paint_status_chip(
                ui,
                &format!("{} shared bind(s)", conflicts.count()),
                StatusChipTone::Conflict,
            );
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let bridge_label = if state.bridge_expanded {
                "Hide Visual Bridge"
            } else {
                "Show Visual Bridge"
            };
            let bridge_btn = ui.add(
                egui::Button::new(
                    RichText::new(bridge_label)
                        .font(ui_medium(11.5))
                        .color(TEXT_SECONDARY),
                )
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                .corner_radius(CornerRadius::same(7))
                .min_size(Vec2::new(0.0, 28.0)),
            );
            paint_focus_ring_with_radius(ui, &bridge_btn, 7);
            if let Some(z) = zone.as_deref_mut() {
                z.register_with_rect(bridge_btn.id, bridge_btn.rect);
            }
            if bridge_btn.clicked() {
                state.bridge_expanded = !state.bridge_expanded;
            }
        });
    });
}

fn scope_pill_button(
    ui: &mut Ui,
    label: &str,
    active: bool,
    amber_dot: bool,
    enabled: bool,
) -> egui::Response {
    let font = if active {
        ui_semibold(12.0)
    } else {
        ui_medium(12.0)
    };
    let text_color = if !enabled {
        TEXT_MUTED
    } else if active && amber_dot {
        BUILDING
    } else if active {
        TEXT
    } else {
        TEXT_SECONDARY
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, text_color);
    let dot_extra = if amber_dot { 12.0 } else { 0.0 };
    let size = Vec2::new((galley.size().x + 22.0 + dot_extra).min(240.0), 28.0);
    let sense = if enabled {
        Sense::CLICK | Sense::FOCUSABLE
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let fill = if active && amber_dot {
        Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 28)
    } else if active {
        RAISED
    } else if enabled && resp.hovered() {
        SURFACE_ELEVATED
    } else {
        Color32::TRANSPARENT
    };
    let stroke = if active && amber_dot {
        Stroke::new(1.2, BUILDING)
    } else if active {
        Stroke::new(1.0, HAIRLINE_STRONG)
    } else {
        Stroke::NONE
    };
    ui.painter()
        .rect(rect, CornerRadius::same(7), fill, stroke, StrokeKind::Inside);
    paint_focus_ring_with_radius(ui, &resp, 7);

    let mut x = rect.left() + 11.0;
    if amber_dot {
        ui.painter()
            .circle_filled(Pos2::new(x + 3.0, rect.center().y), 3.2, BUILDING);
        x += 12.0;
    }
    ui.painter().galley(
        Pos2::new(x, rect.center().y - galley.size().y * 0.5),
        galley,
        text_color,
    );
    resp
}

fn draw_left_rail(
    ui: &mut Ui,
    rail_w: f32,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    // 1. P1–P4 Port Switcher
    draw_port_switcher(ui, rail_w, snapshot, zone.as_deref_mut(), actions);
    ui.add_space(7.0);

    // 2. Device + Pad/Keys + Controller Profile Card
    draw_device_profile_card(ui, rail_w, snapshot, state, zone.as_deref_mut(), actions);
    ui.add_space(7.0);

    // 3. Layout Presets Card (Built-in + Custom + Save/Duplicate/Rename/Delete/Reset)
    draw_presets_card(ui, rail_w, snapshot, state, zone.as_deref_mut(), actions);
    ui.add_space(7.0);

    // 4. Bottom Dual Cards: Octagonal Gate + Pak & Haptics (strictly bounded to `rail_w`)
    if rail_w >= 280.0 {
        let gap = 8.0;
        let half_w = ((rail_w - gap) * 0.5).floor();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.allocate_ui_with_layout(
                Vec2::new(half_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(half_w);
                    ui.set_max_width(half_w);
                    draw_octagonal_gate_card(ui, half_w, snapshot, zone.as_deref_mut(), actions);
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(half_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(half_w);
                    ui.set_max_width(half_w);
                    draw_pak_haptics_card(ui, half_w, snapshot, zone.as_deref_mut(), actions);
                },
            );
        });
    } else {
        draw_octagonal_gate_card(ui, rail_w, snapshot, zone.as_deref_mut(), actions);
        ui.add_space(7.0);
        draw_pak_haptics_card(ui, rail_w, snapshot, zone.as_deref_mut(), actions);
    }
}

fn draw_port_switcher(
    ui: &mut Ui,
    rail_w: f32,
    snapshot: &ControlsInspectorSnapshot<'_>,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let gap = 6.0;
    let cell_w = ((rail_w - gap * 3.0) * 0.25).floor().max(52.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for port in &snapshot.ports {
            let active = port.port == snapshot.selected_port;
            let (rect, resp) =
                ui.allocate_exact_size(Vec2::new(cell_w, 38.0), Sense::CLICK | Sense::FOCUSABLE);
            if let Some(z) = zone.as_deref_mut() {
                z.register_with_rect(resp.id, rect);
            }
            let fill = if active {
                Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 22)
            } else if resp.hovered() {
                CARD_BG_HOVER
            } else {
                CARD_BG
            };
            let stroke = if active {
                Stroke::new(1.5, BUILDING)
            } else {
                Stroke::new(1.0, HAIRLINE_STRONG)
            };
            ui.painter()
                .rect(rect, CornerRadius::same(9), fill, stroke, StrokeKind::Inside);
            paint_focus_ring_with_radius(ui, &resp, 9);

            ui.painter().text(
                Pos2::new(rect.left() + 10.0, rect.center().y),
                Align2::LEFT_CENTER,
                format!("P{}", port.port),
                ui_semibold(13.0),
                if active {
                    BUILDING
                } else if port.connected {
                    TEXT
                } else {
                    TEXT_MUTED
                },
            );
            let dot_color = if port.guest_motor_active {
                BUILDING
            } else if port.connected {
                READY
            } else {
                Color32::from_rgb(0x3B, 0x42, 0x54)
            };
            ui.painter()
                .circle_filled(Pos2::new(rect.right() - 12.0, rect.center().y), 3.5, dot_color);

            if resp.clicked() && !active {
                actions.push(ControlsAction::SelectPort(port.port));
            }
        }
    });
}

fn draw_device_profile_card(
    ui: &mut Ui,
    outer_w: f32,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let port = snapshot.active_port();
    let profile = port.effective_profile;
    let inner_w = (outer_w - 20.0).max(160.0);
    panel_card().show(ui, |ui| {
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);
        ui.spacing_mut().item_spacing.y = 7.0;

        // Top row: Detected device name + Pad/Keys toggle
        ui.horizontal(|ui| {
            let dot_color = if port.connected { READY } else { TEXT_MUTED };
            let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            ui.painter().circle_filled(dot_rect.center(), 3.6, dot_color);

            let device_title = port
                .device_name
                .filter(|s| !s.is_empty())
                .unwrap_or(if port.connected {
                    profile.label()
                } else {
                    "Keyboard Only"
                });
            let max_name_w = (ui.available_width() - 102.0).max(80.0);
            ui.allocate_ui_with_layout(
                Vec2::new(max_name_w, 22.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(device_title)
                                .font(ui_semibold(13.0))
                                .color(TEXT),
                        )
                        .truncate(),
                    );
                },
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::Frame::new()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                    .corner_radius(CornerRadius::same(7))
                    .inner_margin(egui::Margin::same(2))
                    .show(ui, |ui| {
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            for (mode, label) in
                                [(InputEditMode::Pad, "Pad"), (InputEditMode::Keys, "Keys")]
                            {
                                let active = state.edit_mode == mode;
                                let btn = ui.add(
                                    egui::Button::new(
                                        RichText::new(label)
                                            .font(if active {
                                                ui_semibold(11.0)
                                            } else {
                                                ui_medium(11.0)
                                            })
                                            .color(if active { TEXT } else { TEXT_MUTED }),
                                    )
                                    .fill(if active { RAISED } else { Color32::TRANSPARENT })
                                    .stroke(if active {
                                        Stroke::new(1.0, HAIRLINE_STRONG)
                                    } else {
                                        Stroke::NONE
                                    })
                                    .corner_radius(CornerRadius::same(5))
                                    .min_size(Vec2::new(40.0, 22.0)),
                                );
                                paint_focus_ring_with_radius(ui, &btn, 5);
                                if let Some(z) = zone.as_deref_mut() {
                                    z.register_with_rect(btn.id, btn.rect);
                                }
                                if btn.clicked() && !active {
                                    state.edit_mode = mode;
                                    state.edit_mode_pinned = true;
                                }
                            }
                        });
                    });
            });
        });

        // Divider
        let div_rect = ui.available_rect_before_wrap();
        ui.painter().hline(
            div_rect.x_range(),
            ui.cursor().top(),
            Stroke::new(1.0, HAIRLINE),
        );
        ui.add_space(2.0);

        // Controller Profile selector row + Auto/Manual chip (bounded width so left rail never overflows)
        let row_w = ui.available_width();
        ui.horizontal(|ui| {
            let left_w = (row_w - 178.0).max(88.0);
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 28.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_max_width(left_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(
                        RichText::new("Profile")
                            .font(ui_semibold(11.5))
                            .color(TEXT_SECONDARY),
                    );
                    ui.label(
                        RichText::new(if port.profile_is_auto {
                            "Auto-detected"
                        } else {
                            "Manual override"
                        })
                        .font(ui_regular(10.0))
                        .color(TEXT_MUTED),
                    );
                },
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let badge = if port.profile_is_auto { "Auto" } else { "Manual" };
                paint_status_chip(
                    ui,
                    badge,
                    if port.profile_is_auto {
                        StatusChipTone::Auto
                    } else {
                        StatusChipTone::Muted
                    },
                );
                let combo_id = ui.make_persistent_id(("ctrl-profile-combo", port.port));
                let combo_resp = egui::ComboBox::from_id_salt(combo_id)
                    .width(120.0)
                    .selected_text(
                        RichText::new(profile.label())
                            .font(ui_medium(11.5))
                            .color(TEXT),
                    )
                    .show_ui(ui, |ui| {
                        let auto_label = format!("Auto ({})", port.detected_profile.label());
                        if ui
                            .selectable_label(port.profile_is_auto, auto_label)
                            .clicked()
                        {
                            actions.push(ControlsAction::SetProfileOverride {
                                port: port.port,
                                profile: None,
                            });
                        }
                        ui.separator();
                        for candidate in ControllerProfile::ALL {
                            let selected = !port.profile_is_auto && profile == candidate;
                            if ui.selectable_label(selected, candidate.label()).clicked() {
                                actions.push(ControlsAction::SetProfileOverride {
                                    port: port.port,
                                    profile: Some(candidate),
                                });
                            }
                        }
                    })
                    .response;
                paint_focus_ring_with_radius(ui, &combo_resp, 7);
                if let Some(z) = zone.as_deref_mut() {
                    z.register_with_rect(combo_resp.id, combo_resp.rect);
                }
            });
        });
    });
}

fn draw_presets_card(
    ui: &mut Ui,
    outer_w: f32,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let inner_w = (outer_w - 20.0).max(160.0);
    panel_card().show(ui, |ui| {
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);
        ui.spacing_mut().item_spacing.y = 7.0;

        // Card header: "Layout Presets" + Duplicate / Rename / Delete
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Layout Presets")
                    .font(ui_semibold(12.5))
                    .color(TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if let Some(custom) = snapshot.active_custom_preset() {
                    let del_btn = inline_text_action(ui, "Delete", ALERT);
                    if let Some(z) = zone.as_deref_mut() {
                        z.register_with_rect(del_btn.id, del_btn.rect);
                    }
                    if del_btn.clicked() {
                        state.confirm_delete_preset_id = Some(custom.id.to_owned());
                    }

                    let ren_btn = inline_text_action(ui, "Rename", TEXT_SECONDARY);
                    if let Some(z) = zone.as_deref_mut() {
                        z.register_with_rect(ren_btn.id, ren_btn.rect);
                    }
                    if ren_btn.clicked() {
                        state.preset_editor = Some(PresetEditorMode::Rename {
                            id: custom.id.to_owned(),
                        });
                        state.preset_name_buf = custom.name.to_owned();
                        state.focus_preset_name_next = true;
                        state.confirm_delete_preset_id = None;
                    }
                }

                let dup_btn = inline_text_action(ui, "Duplicate", TEXT_SECONDARY);
                if let Some(z) = zone.as_deref_mut() {
                    z.register_with_rect(dup_btn.id, dup_btn.rect);
                }
                if dup_btn.clicked() {
                    state.preset_editor = Some(PresetEditorMode::Duplicate {
                        source_id: snapshot.active_preset_id.to_owned(),
                    });
                    state.preset_name_buf = format!("{} Copy", snapshot.active_preset_label());
                    state.focus_preset_name_next = true;
                    state.confirm_delete_preset_id = None;
                }
            });
        });

        // 2-column grid of Built-in Presets + Custom Presets + `+ Save Preset`
        let gap = 6.0;
        let card_w = ((ui.available_width() - gap) * 0.5).floor().max(110.0);

        // Built-in presets (2x2 grid)
        for pair in BuiltInPreset::ALL.chunks(2) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for &preset in pair {
                    let active = snapshot.active_preset_id == preset.id();
                    let resp = preset_tile(
                        ui,
                        card_w,
                        preset.label(),
                        preset.subtitle(),
                        active,
                        false,
                    );
                    if let Some(z) = zone.as_deref_mut() {
                        z.register_with_rect(resp.id, resp.rect);
                    }
                    if resp.clicked() && !active {
                        state.confirm_delete_preset_id = None;
                        actions.push(ControlsAction::SelectPreset(preset.id().to_owned()));
                    }
                }
            });
        }

        // Custom user presets + dashed `+ Save Preset` card in 2-column flow.
        enum CustomSlot<'a> {
            Preset(super::model::CustomPresetSummary<'a>),
            SaveNew,
        }
        let mut slots: Vec<CustomSlot<'_>> = snapshot
            .custom_presets
            .iter()
            .copied()
            .map(CustomSlot::Preset)
            .collect();
        slots.push(CustomSlot::SaveNew);

        for pair in slots.chunks(2) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for slot in pair {
                    match *slot {
                        CustomSlot::Preset(custom) => {
                            let active = snapshot.active_preset_id == custom.id;
                            let resp = preset_tile(
                                ui,
                                card_w,
                                custom.name,
                                custom.subtitle,
                                active,
                                true,
                            );
                            if let Some(z) = zone.as_deref_mut() {
                                z.register_with_rect(resp.id, resp.rect);
                            }
                            if resp.clicked() && !active {
                                state.confirm_delete_preset_id = None;
                                actions.push(ControlsAction::SelectPreset(custom.id.to_owned()));
                            }
                        }
                        CustomSlot::SaveNew => {
                            let resp = save_preset_dashed_tile(ui, card_w);
                            if let Some(z) = zone.as_deref_mut() {
                                z.register_with_rect(resp.id, resp.rect);
                            }
                            if resp.clicked() {
                                state.preset_editor = Some(PresetEditorMode::SaveNew);
                                state.preset_name_buf = format!(
                                    "Custom {}",
                                    snapshot.custom_presets.len() + 1
                                );
                                state.focus_preset_name_next = true;
                                state.confirm_delete_preset_id = None;
                            }
                        }
                    }
                }
            });
        }

        // Inline Preset Name Editor (Save / Duplicate / Rename)
        if let Some(editor_mode) = state.preset_editor.clone() {
            egui::Frame::new()
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.2, BUILDING))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let heading = match &editor_mode {
                        PresetEditorMode::SaveNew => "Save current bindings as Custom Preset",
                        PresetEditorMode::Duplicate { .. } => "Duplicate preset as",
                        PresetEditorMode::Rename { .. } => "Rename custom preset",
                    };
                    ui.label(RichText::new(heading).font(ui_semibold(11.5)).color(BUILDING));
                    let field = ui.add(
                        egui::TextEdit::singleline(&mut state.preset_name_buf)
                            .hint_text("Preset name...")
                            .char_limit(32)
                            .desired_width(ui.available_width()),
                    );
                    if let Some(z) = zone.as_deref_mut() {
                        z.register_text_edit_with_rect(field.id, true, field.rect);
                    }
                    if std::mem::take(&mut state.focus_preset_name_next) {
                        field.request_focus();
                    }
                    let enter_commit =
                        field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let trimmed = state.preset_name_buf.trim().to_owned();
                    let can_commit = !trimmed.is_empty();
                    ui.horizontal(|ui| {
                        let save_btn = ui.add_enabled(
                            can_commit,
                            egui::Button::new(
                                RichText::new("Save")
                                    .font(ui_semibold(11.5))
                                    .color(if can_commit {
                                        Color32::from_rgb(0x11, 0x13, 0x1A)
                                    } else {
                                        TEXT_MUTED
                                    }),
                            )
                            .fill(if can_commit { BUILDING } else { RAISED })
                            .corner_radius(CornerRadius::same(6)),
                        );
                        if let Some(z) = zone.as_deref_mut() {
                            z.register_enabled_with_rect(save_btn.id, can_commit, save_btn.rect);
                        }
                        let cancel_btn = ui.add(
                            egui::Button::new(
                                RichText::new("Cancel")
                                    .font(ui_medium(11.5))
                                    .color(TEXT_SECONDARY),
                            )
                            .fill(RAISED)
                            .corner_radius(CornerRadius::same(6)),
                        );
                        if let Some(z) = zone.as_deref_mut() {
                            z.register_with_rect(cancel_btn.id, cancel_btn.rect);
                        }

                        if (save_btn.clicked() || enter_commit) && can_commit {
                            match editor_mode {
                                PresetEditorMode::SaveNew => {
                                    actions.push(ControlsAction::SaveCustomPreset {
                                        name: trimmed,
                                    });
                                }
                                PresetEditorMode::Duplicate { source_id } => {
                                    actions.push(ControlsAction::DuplicatePreset {
                                        source_id,
                                        new_name: trimmed,
                                    });
                                }
                                PresetEditorMode::Rename { id } => {
                                    actions.push(ControlsAction::RenameCustomPreset {
                                        id,
                                        new_name: trimmed,
                                    });
                                }
                            }
                            state.preset_editor = None;
                        } else if cancel_btn.clicked() {
                            state.preset_editor = None;
                        }
                    });
                });
        }

        // Inline confirm delete banner for a custom preset
        if let Some(del_id) = state.confirm_delete_preset_id.clone() {
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 20))
                .stroke(Stroke::new(1.0, ALERT))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(7))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Delete custom preset?")
                                .font(ui_medium(11.5))
                                .color(ALERT),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let cancel = ui.small_button("Cancel");
                            let confirm = ui.add(
                                egui::Button::new(
                                    RichText::new("Delete").font(ui_semibold(11.0)).color(ALERT),
                                )
                                .fill(RAISED)
                                .stroke(Stroke::new(1.0, ALERT))
                                .corner_radius(CornerRadius::same(5)),
                            );
                            if confirm.clicked() {
                                actions.push(ControlsAction::DeleteCustomPreset { id: del_id });
                                state.confirm_delete_preset_id = None;
                            } else if cancel.clicked() {
                                state.confirm_delete_preset_id = None;
                            }
                        });
                    });
                });
        }

        // Footer row: Using <Preset> (<Scope>) + Reset to Default
        ui.horizontal(|ui| {
            let scope_tag = match snapshot.scope {
                ControlScope::Global => "All Games",
                ControlScope::PerGame => "This Game",
            };
            ui.label(
                RichText::new(format!(
                    "Using: {} ({scope_tag})",
                    snapshot.active_preset_label()
                ))
                .font(ui_regular(11.0))
                .color(TEXT_MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if state.confirm_reset_armed {
                    let cancel = ui.small_button("Cancel");
                    let confirm = ui.add(
                        egui::Button::new(
                            RichText::new("Confirm Reset")
                                .font(ui_semibold(11.0))
                                .color(ALERT),
                        )
                        .fill(RAISED)
                        .stroke(Stroke::new(1.0, ALERT))
                        .corner_radius(CornerRadius::same(6)),
                    );
                    if confirm.clicked() {
                        state.confirm_reset_armed = false;
                        actions.push(ControlsAction::ResetToDefault);
                    } else if cancel.clicked() {
                        state.confirm_reset_armed = false;
                    }
                } else {
                    let reset_btn = ui.add(
                        egui::Button::new(
                            RichText::new("Reset to Default")
                                .font(ui_medium(11.0))
                                .color(TEXT_SECONDARY),
                        )
                        .fill(SURFACE_ELEVATED)
                        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                        .corner_radius(CornerRadius::same(6))
                        .min_size(Vec2::new(0.0, 24.0)),
                    );
                    paint_focus_ring_with_radius(ui, &reset_btn, 6);
                    if let Some(z) = zone.as_deref_mut() {
                        z.register_with_rect(reset_btn.id, reset_btn.rect);
                    }
                    if reset_btn.clicked() {
                        if snapshot.scope == ControlScope::PerGame && snapshot.has_game_override {
                            // 1-click Reset to Default for Per-Game override!
                            actions.push(ControlsAction::ResetToDefault);
                        } else {
                            state.confirm_reset_armed = true;
                        }
                    }
                }
            });
        });
    });
}

fn preset_tile(
    ui: &mut Ui,
    width: f32,
    title: &str,
    subtitle: &str,
    active: bool,
    is_custom: bool,
) -> egui::Response {
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::CLICK | Sense::FOCUSABLE);
    let fill = if active {
        Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 20)
    } else if resp.hovered() {
        CARD_BG_HOVER
    } else {
        SURFACE
    };
    let stroke = if active {
        Stroke::new(1.4, BUILDING)
    } else {
        Stroke::new(1.0, HAIRLINE_STRONG)
    };
    ui.painter()
        .rect(rect, CornerRadius::same(8), fill, stroke, StrokeKind::Inside);
    paint_focus_ring_with_radius(ui, &resp, 8);

    // Title (single-line ellipsized so long names never wrap onto the subtitle)
    let badge_reserve = if active || is_custom { 48.0 } else { 8.0 };
    let max_title_w = (width - 14.0 - badge_reserve).max(40.0);
    let mut title_job = egui::text::LayoutJob::single_section(
        title.to_owned(),
        egui::TextFormat::simple(ui_semibold(11.0), TEXT),
    );
    title_job.wrap = egui::text::TextWrapping {
        max_width: max_title_w,
        max_rows: 1,
        break_anywhere: false,
        overflow_character: Some('…'),
    };
    let title_galley = ui.painter().layout_job(title_job);
    ui.painter().galley(
        Pos2::new(rect.left() + 8.0, rect.top() + 8.0),
        title_galley,
        TEXT,
    );

    // Subtitle
    ui.painter().text(
        Pos2::new(rect.left() + 8.0, rect.bottom() - 12.0),
        Align2::LEFT_CENTER,
        subtitle,
        ui_regular(9.5),
        TEXT_MUTED,
    );

    // Badge ("Active" amber or "Custom" muted)
    if active || is_custom {
        let (badge_text, bg, fg) = if active {
            ("Active", BUILDING, Color32::from_rgb(0x11, 0x13, 0x1A))
        } else {
            ("Custom", RAISED, TEXT_SECONDARY)
        };
        let bg_galley = ui
            .painter()
            .layout_no_wrap(badge_text.to_owned(), ui_semibold(9.0), fg);
        let bw = bg_galley.size().x + 10.0;
        let brect = Rect::from_min_size(
            Pos2::new(rect.right() - bw - 7.0, rect.top() + 7.0),
            Vec2::new(bw, 16.0),
        );
        ui.painter().rect_filled(brect, CornerRadius::same(4), bg);
        let tp = Align2::CENTER_CENTER.align_size_within_rect(bg_galley.size(), brect);
        ui.painter().galley(tp.min, bg_galley, fg);
    }

    resp
}

fn save_preset_dashed_tile(ui: &mut Ui, width: f32) -> egui::Response {
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::CLICK | Sense::FOCUSABLE);
    let fill = if resp.hovered() {
        Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 24)
    } else {
        Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 10)
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(8),
        fill,
        Stroke::new(1.1, Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 145)),
        StrokeKind::Inside,
    );
    paint_focus_ring_with_radius(ui, &resp, 8);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        "+ Save Preset",
        ui_semibold(12.0),
        BUILDING,
    );
    resp
}

fn draw_octagonal_gate_card(
    ui: &mut Ui,
    outer_w: f32,
    snapshot: &ControlsInspectorSnapshot<'_>,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let dz_pct = (snapshot.deadzone.clamp(0.0, 0.5) * 100.0).round() as u8;
    let inner_w = (outer_w - 20.0).max(110.0);
    panel_card().show(ui, |ui| {
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);
        ui.spacing_mut().item_spacing.y = 5.0;

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Octagonal Gate")
                    .font(ui_semibold(11.5))
                    .color(TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("DZ {dz_pct}%"))
                        .font(mono_semibold(11.0))
                        .color(BUILDING),
                );
            });
        });

        ui.horizontal_top(|ui| {
            let side = 62.0;
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
            let painter = ui.painter();
            painter.rect(
                rect,
                CornerRadius::same(8),
                CANVAS,
                Stroke::new(1.0, HAIRLINE),
                StrokeKind::Inside,
            );
            let center = rect.center();
            let radius = side * 0.40;
            let d = radius * N64_OCTAGON_DIAGONAL_RATIO;
            let verts = vec![
                center + Vec2::new(0.0, -radius),
                center + Vec2::new(d, -d),
                center + Vec2::new(radius, 0.0),
                center + Vec2::new(d, d),
                center + Vec2::new(0.0, radius),
                center + Vec2::new(-d, d),
                center + Vec2::new(-radius, 0.0),
                center + Vec2::new(-d, -d),
            ];
            painter.add(Shape::convex_polygon(
                verts,
                SURFACE_ELEVATED,
                Stroke::new(1.1, TEXT_MUTED),
            ));
            let dz_r = (radius * snapshot.deadzone.clamp(0.0, 0.5)).max(2.0);
            painter.circle_stroke(center, dz_r, Stroke::new(0.9, HAIRLINE_STRONG));

            let (rx, ry) = snapshot.raw_stick;
            let (fx, fy) = apply_deadzone_f(rx, ry, snapshot.deadzone);
            let (nx, ny) = if snapshot.n64_stick.0 != 0 || snapshot.n64_stick.1 != 0 {
                (
                    (f32::from(snapshot.n64_stick.0) / N64_STICK_VISUAL_SCALE).clamp(-1.0, 1.0),
                    (f32::from(snapshot.n64_stick.1) / N64_STICK_VISUAL_SCALE).clamp(-1.0, 1.0),
                )
            } else {
                (fx, fy)
            };
            let tip = center + Vec2::new(nx, -ny) * radius;
            if nx.abs() > 0.01 || ny.abs() > 0.01 {
                painter.line_segment([center, tip], Stroke::new(1.8, BUILDING));
                painter.circle(tip, 4.0, BUILDING, Stroke::new(1.2, FOCUS_RING));
            } else {
                painter.circle_filled(center, 3.2, TEXT_SECONDARY);
            }

            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(
                    RichText::new(format!("X: {:+}", snapshot.n64_stick.0))
                        .font(mono_medium(10.5))
                        .color(TEXT_SECONDARY),
                );
                ui.label(
                    RichText::new(format!("Y: {:+}", snapshot.n64_stick.1))
                        .font(mono_medium(10.5))
                        .color(TEXT_SECONDARY),
                );
                ui.label(
                    RichText::new(if snapshot.octagonal_gate {
                        "Notch: 0.85"
                    } else {
                        "Circular"
                    })
                    .font(ui_regular(9.5))
                    .color(TEXT_MUTED),
                );
            });
        });

        let mut dz = snapshot.deadzone.clamp(0.0, 0.5);
        let slider = ui.add(
            egui::Slider::new(&mut dz, 0.0..=0.5)
                .show_value(false)
                .trailing_fill(true),
        );
        paint_focus_ring_with_radius(ui, &slider, 6);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(slider.id, slider.rect);
        }
        let commit = slider.drag_stopped() || (slider.changed() && !slider.dragged());
        if slider.changed() || commit {
            actions.push(ControlsAction::SetDeadzone {
                deadzone: dz,
                commit,
            });
        }

        // Calibration action when exposed by host
        match snapshot.calibration {
            StickCalibration::Hidden => {}
            StickCalibration::Idle {
                suggest,
                saved,
                failed,
                centered,
            } => {
                if failed {
                    ui.label(RichText::new("Save failed").font(ui_regular(9.5)).color(ALERT));
                } else if saved {
                    ui.label(RichText::new("Calibrated").font(ui_regular(9.5)).color(READY));
                } else if suggest {
                    ui.label(
                        RichText::new("Short stick travel")
                            .font(ui_regular(9.5))
                            .color(BUILDING),
                    );
                }
                let cal = ui.add_enabled(
                    centered,
                    egui::Button::new(
                        RichText::new("Calibrate stick")
                            .font(ui_medium(10.5))
                            .color(if centered { TEXT } else { TEXT_MUTED }),
                    )
                    .fill(SURFACE_ELEVATED)
                    .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(ui.available_width(), 24.0)),
                );
                if let Some(z) = zone.as_deref_mut() {
                    z.register_enabled_with_rect(cal.id, centered, cal.rect);
                }
                if cal.clicked() {
                    actions.push(ControlsAction::CalibrateStick);
                }
            }
            StickCalibration::Measuring { ready } => {
                ui.label(
                    RichText::new("Circle edge slowly")
                        .font(ui_regular(9.5))
                        .color(BUILDING),
                );
                ui.horizontal(|ui| {
                    let save = ui.add_enabled(ready, egui::Button::new("Save for next game"));
                    let cancel = ui.button("Cancel");
                    if save.clicked() {
                        actions.push(ControlsAction::SaveStickCalibration);
                    }
                    if cancel.clicked() {
                        actions.push(ControlsAction::CancelStickCalibration);
                    }
                });
            }
        }
    });
}

fn draw_pak_haptics_card(
    ui: &mut Ui,
    outer_w: f32,
    snapshot: &ControlsInspectorSnapshot<'_>,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let port = snapshot.active_port();
    let locked = snapshot.pak_locked_reason.is_some();
    let inner_w = (outer_w - 20.0).max(110.0);

    panel_card().show(ui, |ui| {
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);
        ui.spacing_mut().item_spacing.y = 6.0;

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Pak & Haptics")
                    .font(ui_semibold(11.5))
                    .color(TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (label, color) = if !snapshot.rumble_enabled {
                    ("Muted", TEXT_MUTED)
                } else if port.rumble_ready {
                    ("Ready", READY)
                } else {
                    ("No FF", TEXT_MUTED)
                };
                ui.label(RichText::new(label).font(ui_semibold(10.5)).color(color));
            });
        });

        // Segmented Pak Selector (`Rumble` / `Mem` / `None`, bounded strictly to `inner_w`)
        let seg_inner = (inner_w - 6.0).max(96.0);
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(egui::Margin::same(2))
            .show(ui, |ui| {
                ui.set_width(seg_inner);
                let btn_w = ((seg_inner - 4.0) / 3.0).floor().max(28.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for (choice, label) in [
                        (P1AccessoryChoice::RumblePak, "Rumble"),
                        (P1AccessoryChoice::ControllerPak, "Mem"),
                        (P1AccessoryChoice::None, "None"),
                    ] {
                        let active = snapshot.pak_choice == choice;
                        let resp = ui.add_enabled(
                            !locked,
                            egui::Button::new(
                                RichText::new(label)
                                    .font(if active { ui_semibold(10.0) } else { ui_medium(10.0) })
                                    .color(if active { TEXT } else { TEXT_MUTED }),
                            )
                            .fill(if active { RAISED } else { Color32::TRANSPARENT })
                            .stroke(if active {
                                Stroke::new(1.0, HAIRLINE_STRONG)
                            } else {
                                Stroke::NONE
                            })
                            .corner_radius(CornerRadius::same(5))
                            .min_size(Vec2::new(btn_w, 24.0)),
                        );
                        paint_focus_ring_with_radius(ui, &resp, 5);
                        if let Some(z) = zone.as_deref_mut() {
                            z.register_enabled_with_rect(resp.id, !locked, resp.rect);
                        }
                        if resp.clicked() && !active {
                            actions.push(ControlsAction::SetPak(choice));
                        }
                    }
                });
            });

        // Test Rumble button (full width, warm amber icon indicator)
        let can_test = snapshot.rumble_enabled && port.rumble_ready && !port.test_rumble_active;
        let test_label = if port.test_rumble_active {
            "Testing..."
        } else {
            "Test Rumble"
        };
        let test_btn = ui.add_enabled(
            can_test,
            egui::Button::new(
                RichText::new(test_label)
                    .font(ui_semibold(11.5))
                    .color(if can_test { TEXT } else { TEXT_MUTED }),
            )
            .fill(SURFACE_ELEVATED)
            .stroke(Stroke::new(
                1.0,
                if can_test { BUILDING } else { HAIRLINE_STRONG },
            ))
            .corner_radius(CornerRadius::same(7))
            .min_size(Vec2::new(ui.available_width(), 30.0)),
        );
        paint_focus_ring_with_radius(ui, &test_btn, 7);
        if let Some(z) = zone.as_deref_mut() {
            z.register_enabled_with_rect(test_btn.id, can_test, test_btn.rect);
        }
        if test_btn.clicked() {
            actions.push(ControlsAction::TestRumble { port: port.port });
        }

        // Compact haptics mute toggle
        let mut haptics_on = snapshot.rumble_enabled;
        let cb = ui.checkbox(
            &mut haptics_on,
            RichText::new("Host Haptics")
                .font(ui_regular(10.5))
                .color(TEXT_SECONDARY),
        );
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(cb.id, cb.rect);
        }
        if cb.changed() {
            actions.push(ControlsAction::SetRumbleEnabled(haptics_on));
        }

        if snapshot.pak_restart_required {
            let restart = ui.add(
                egui::Button::new(
                    RichText::new("Restart to apply Pak")
                        .font(ui_semibold(10.0))
                        .color(BUILDING),
                )
                .fill(Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 20))
                .stroke(Stroke::new(1.0, BUILDING))
                .corner_radius(CornerRadius::same(6))
                .min_size(Vec2::new(ui.available_width(), 22.0)),
            );
            if restart.clicked() {
                actions.push(ControlsAction::RestartForPak);
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_right_pane(
    ui: &mut Ui,
    pane_w: f32,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    conflicts: &ConflictMap,
    capture: &mut Option<Capture>,
    compact_bridge: bool,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let profile = snapshot.active_port().effective_profile;
    ui.set_width(pane_w);
    ui.set_max_width(pane_w);

    // 1. Comp C Live Dual-Controller Visual Bridge (approved hybrid element!)
    if state.bridge_expanded {
        draw_dual_controller_bridge(
            ui,
            snapshot,
            conflicts,
            state.edit_mode,
            state.inspected_button,
            state.inspecting_stick,
            *capture,
            compact_bridge,
            actions,
        );
        ui.add_space(7.0);
    }

    // Track hover/focus during this frame so the bridge stays live.
    let mut next_inspected_button = state.inspected_button;
    let mut next_inspecting_stick = false;

    // 2. Face & Triggers section
    section_row_header(
        ui,
        pane_w,
        "Face & Triggers",
        &format!("{} glyphs · Click or press A to rebind", profile.short_label()),
    );
    draw_binding_grid_2col(
        ui,
        pane_w,
        &FACE_AND_TRIGGERS,
        snapshot,
        profile,
        state.edit_mode,
        conflicts,
        capture,
        &mut next_inspected_button,
        zone.as_deref_mut(),
        actions,
    );

    ui.add_space(7.0);

    // 3. Yellow C-Buttons section
    let c_right_stick = snapshot.bindings[N64Button::CUp.index()]
        .pad_button
        .is_none_or(super::model::PhysicalButton::is_right_stick);
    section_row_header(
        ui,
        pane_w,
        "Yellow C-Buttons",
        if c_right_stick {
            "Mapped to Right Stick by default"
        } else {
            "Dedicated digital C-buttons"
        },
    );
    draw_binding_grid_2col(
        ui,
        pane_w,
        &YELLOW_C_BUTTONS,
        snapshot,
        profile,
        state.edit_mode,
        conflicts,
        capture,
        &mut next_inspected_button,
        zone.as_deref_mut(),
        actions,
    );

    ui.add_space(7.0);

    // 4. Analog Stick & D-Pad section
    section_row_header(
        ui,
        pane_w,
        "Analog Stick & D-Pad",
        if snapshot.octagonal_gate {
            "Octagonal 0.85 diagonal scaling"
        } else {
            "Circular analog stick response"
        },
    );
    let gap = 8.0;
    let col_w = ((pane_w - gap) * 0.5).floor().max(180.0);
    let dz_pct = (snapshot.deadzone.clamp(0.0, 0.5) * 100.0).round() as u8;
    let stick_keys_summary = format_stick_keys_summary(&snapshot.stick_key_labels);
    let dpad_keys_summary = format_dpad_keys_summary(&snapshot.bindings);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        let stick_resp = draw_summary_binding_card(
            ui,
            col_w,
            "LS",
            "Analog Stick",
            &format!(
                "Deadzone {dz_pct}% · {}",
                if snapshot.octagonal_gate {
                    "Octagonal"
                } else {
                    "Circular"
                }
            ),
            &stick_keys_summary,
            "L-Stick",
            state.stick_dpad_expanded,
        );
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(stick_resp.id, stick_resp.rect);
        }
        if stick_resp.hovered() || stick_resp.has_focus() {
            next_inspecting_stick = true;
        }
        if stick_resp.clicked() {
            state.stick_dpad_expanded = !state.stick_dpad_expanded;
        }

        let dpad_resp = draw_summary_binding_card(
            ui,
            col_w,
            "+",
            "D-Pad",
            "4-way digital",
            &dpad_keys_summary,
            "D-Pad",
            state.stick_dpad_expanded,
        );
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(dpad_resp.id, dpad_resp.rect);
        }
        if dpad_resp.hovered() || dpad_resp.has_focus() {
            next_inspected_button = Some(N64Button::DUp);
        }
        if dpad_resp.clicked() {
            state.stick_dpad_expanded = !state.stick_dpad_expanded;
        }
    });

    // Expanded individual Stick Directions (keyboard) & 4 D-Pad buttons when clicked or in Keys mode
    if state.stick_dpad_expanded || state.edit_mode == InputEditMode::Keys {
        ui.add_space(6.0);
        draw_binding_grid_2col(
            ui,
            pane_w,
            &DPAD_BUTTONS,
            snapshot,
            profile,
            state.edit_mode,
            conflicts,
            capture,
            &mut next_inspected_button,
            zone.as_deref_mut(),
            actions,
        );
        if state.edit_mode == InputEditMode::Keys {
            ui.add_space(6.0);
            draw_stick_dir_grid_2col(
                ui,
                snapshot,
                capture,
                zone.as_deref_mut(),
                actions,
            );
        }
    }

    state.inspected_button = next_inspected_button;
    state.inspecting_stick = next_inspecting_stick;
}

#[allow(clippy::too_many_arguments)]
fn draw_binding_grid_2col(
    ui: &mut Ui,
    pane_w: f32,
    buttons: &[N64Button],
    snapshot: &ControlsInspectorSnapshot<'_>,
    profile: ControllerProfile,
    edit_mode: InputEditMode,
    conflicts: &ConflictMap,
    capture: &mut Option<Capture>,
    inspected: &mut Option<N64Button>,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let gap = 8.0;
    let col_w = ((pane_w - gap) * 0.5).floor().max(180.0);

    for pair in buttons.chunks(2) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for &btn in pair {
                draw_binding_row_card(
                    ui,
                    col_w,
                    btn,
                    snapshot.bindings[btn.index()],
                    profile,
                    edit_mode,
                    conflicts.conflict_for(btn),
                    capture,
                    inspected,
                    zone.as_deref_mut(),
                    actions,
                );
            }
        });
        ui.add_space(4.0);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_binding_row_card(
    ui: &mut Ui,
    width: f32,
    button: N64Button,
    row: BindingRowData<'_>,
    profile: ControllerProfile,
    edit_mode: InputEditMode,
    conflict_with: Option<N64Button>,
    capture: &mut Option<Capture>,
    inspected: &mut Option<N64Button>,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let is_armed_pad = *capture == Some(Capture::Pad(button));
    let is_armed_key = *capture == Some(Capture::Key(BindTarget::Button(button)));
    let is_armed = is_armed_pad || is_armed_key;
    let has_conflict = conflict_with.is_some();

    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::CLICK | Sense::FOCUSABLE);
    if let Some(z) = zone.as_deref_mut() {
        z.register_with_rect(resp.id, rect);
    }

    if resp.hovered() || resp.has_focus() {
        *inspected = Some(button);
    }

    // Card background & semantic border (Comp B style: amber when rebinding, red when conflicting).
    let fill = if is_armed {
        Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 22)
    } else if has_conflict {
        Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 18)
    } else if resp.hovered() || resp.has_focus() {
        ROW_BG_HOVER
    } else {
        ROW_BG
    };
    let stroke = if is_armed {
        Stroke::new(1.6, BUILDING)
    } else if has_conflict {
        Stroke::new(1.3, ALERT)
    } else if resp.hovered() {
        Stroke::new(1.0, HAIRLINE_STRONG)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(10), fill, stroke, StrokeKind::Inside);
    paint_focus_ring_with_radius(ui, &resp, 10);

    // Left N64 colored circular/square badge
    let badge_center = Pos2::new(rect.left() + 24.0, rect.center().y);
    paint_n64_button_badge(painter, badge_center, 26.0, button);

    // Title + Subtitle
    let text_left = rect.left() + 44.0;
    painter.text(
        Pos2::new(text_left, rect.top() + 14.5),
        Align2::LEFT_CENTER,
        BindingRowData::display_name(button),
        ui_semibold(12.5),
        if is_armed { BUILDING } else { TEXT },
    );

    let (subtitle, sub_color) = if is_armed {
        ("Esc/B to cancel · Del to clear".to_owned(), BUILDING)
    } else if let Some(other) = conflict_with {
        (
            format!("Shared with {}", BindingRowData::display_name(other)),
            ALERT,
        )
    } else {
        (BindingRowData::role_hint(button).to_owned(), TEXT_MUTED)
    };
    painter.text(
        Pos2::new(text_left, rect.bottom() - 12.0),
        Align2::LEFT_CENTER,
        subtitle,
        ui_regular(10.0),
        sub_color,
    );

    // Right side: Armed amber pill OR Primary + Secondary physical badges
    let right_edge = rect.right() - 10.0;
    if is_armed {
        let prompt = if is_armed_key {
            "Press key..."
        } else {
            "Press button..."
        };
        let galley = painter.layout_no_wrap(
            prompt.to_owned(),
            ui_semibold(11.5),
            Color32::from_rgb(0x11, 0x13, 0x1A),
        );
        let pill_w = (galley.size().x + 28.0).min((width - 140.0).max(90.0));
        let pill_rect = Rect::from_min_size(
            Pos2::new(right_edge - pill_w, rect.center().y - 14.0),
            Vec2::new(pill_w, 28.0),
        );
        painter.rect_filled(pill_rect, CornerRadius::same(7), BUILDING);
        painter.circle_filled(
            Pos2::new(pill_rect.left() + 10.0, pill_rect.center().y),
            3.0,
            Color32::from_rgb(0x11, 0x13, 0x1A),
        );
        painter.galley(
            Pos2::new(
                pill_rect.left() + 18.0,
                pill_rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            Color32::from_rgb(0x11, 0x13, 0x1A),
        );
    } else {
        match edit_mode {
            InputEditMode::Pad => {
                // Primary: physical gamepad glyph on the far right
                let pad_w = if let Some(phys) = row.pad_button {
                    paint_physical_button_badge(
                        painter,
                        Pos2::new(right_edge, rect.center().y),
                        profile,
                        phys,
                        26.0,
                        has_conflict,
                    )
                } else {
                    let fallback = row.pad_fallback_label.unwrap_or("--");
                    paint_pill_text(
                        painter,
                        Pos2::new(right_edge, rect.center().y),
                        fallback,
                        26.0,
                        has_conflict,
                    )
                };
                // Secondary: muted keyboard keycap to the left of the pad badge
                if let Some(key) = row.key_label.filter(|s| !s.is_empty()) {
                    paint_keycap_pill(
                        painter,
                        Pos2::new(right_edge - pad_w - 6.0, rect.center().y),
                        key,
                        22.0,
                        false,
                        false,
                    );
                }
            }
            InputEditMode::Keys => {
                // Primary: prominent keyboard keycap on the far right
                let key_text = row.key_label.unwrap_or("--");
                let key_w = paint_keycap_pill(
                    painter,
                    Pos2::new(right_edge, rect.center().y),
                    key_text,
                    26.0,
                    true,
                    has_conflict,
                );
                // Secondary: subtle pad badge to the left
                if let Some(phys) = row.pad_button {
                    paint_physical_button_badge(
                        painter,
                        Pos2::new(right_edge - key_w - 6.0, rect.center().y),
                        profile,
                        phys,
                        22.0,
                        false,
                    );
                }
            }
        }
    }

    // Click or Activate arms capture (clicking an already-armed row cancels it).
    if resp.clicked() {
        if is_armed {
            *capture = None;
            actions.push(ControlsAction::CancelCapture);
        } else {
            let next = match edit_mode {
                InputEditMode::Pad => Capture::Pad(button),
                InputEditMode::Keys => Capture::Key(BindTarget::Button(button)),
            };
            *capture = Some(next);
            actions.push(ControlsAction::ArmCapture(next));
        }
    }
    // Right-click or Delete/Backspace while focused clears the binding immediately.
    let clear_key = resp.has_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace));
    if resp.secondary_clicked() || clear_key {
        *capture = None;
        match edit_mode {
            InputEditMode::Pad => actions.push(ControlsAction::ClearPadBind(button)),
            InputEditMode::Keys => {
                actions.push(ControlsAction::ClearKeyBind(BindTarget::Button(button)));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_summary_binding_card(
    ui: &mut Ui,
    width: f32,
    badge: &str,
    title: &str,
    subtitle: &str,
    keys_label: &str,
    pad_label: &str,
    expanded: bool,
) -> egui::Response {
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::CLICK | Sense::FOCUSABLE);
    let fill = if expanded || resp.hovered() {
        ROW_BG_HOVER
    } else {
        ROW_BG
    };
    let stroke = if expanded {
        Stroke::new(1.0, HAIRLINE_STRONG)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(10), fill, stroke, StrokeKind::Inside);
    paint_focus_ring_with_radius(ui, &resp, 10);

    paint_slate_summary_badge(painter, Pos2::new(rect.left() + 24.0, rect.center().y), 26.0, badge);

    let text_left = rect.left() + 46.0;
    painter.text(
        Pos2::new(text_left, rect.top() + 16.0),
        Align2::LEFT_CENTER,
        title,
        ui_semibold(13.0),
        TEXT,
    );
    painter.text(
        Pos2::new(text_left, rect.bottom() - 13.0),
        Align2::LEFT_CENTER,
        subtitle,
        ui_regular(10.5),
        TEXT_MUTED,
    );

    let right_edge = rect.right() - 10.0;
    let pad_w = paint_pill_text(
        painter,
        Pos2::new(right_edge, rect.center().y),
        pad_label,
        24.0,
        false,
    );
    if !keys_label.is_empty() {
        paint_keycap_pill(
            painter,
            Pos2::new(right_edge - pad_w - 6.0, rect.center().y),
            keys_label,
            22.0,
            false,
            false,
        );
    }

    resp
}

fn draw_stick_dir_grid_2col(
    ui: &mut Ui,
    snapshot: &ControlsInspectorSnapshot<'_>,
    capture: &mut Option<Capture>,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let gap = 8.0;
    let col_w = ((ui.available_width() - gap) * 0.5).floor().max(180.0);
    for pair in StickDir::ALL.chunks(2) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for &dir in pair {
                let armed = *capture == Some(Capture::Key(BindTarget::Stick(dir)));
                let (rect, resp) =
                    ui.allocate_exact_size(Vec2::new(col_w, 42.0), Sense::CLICK | Sense::FOCUSABLE);
                if let Some(z) = zone.as_deref_mut() {
                    z.register_with_rect(resp.id, rect);
                }
                let fill = if armed {
                    Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 22)
                } else if resp.hovered() {
                    ROW_BG_HOVER
                } else {
                    ROW_BG
                };
                ui.painter().rect(
                    rect,
                    CornerRadius::same(8),
                    fill,
                    Stroke::new(if armed { 1.4 } else { 1.0 }, if armed { BUILDING } else { HAIRLINE }),
                    StrokeKind::Inside,
                );
                paint_focus_ring_with_radius(ui, &resp, 8);

                ui.painter().text(
                    Pos2::new(rect.left() + 12.0, rect.center().y),
                    Align2::LEFT_CENTER,
                    dir.label(),
                    ui_medium(12.0),
                    if armed { BUILDING } else { TEXT_SECONDARY },
                );
                let key_text = if armed {
                    "Press key..."
                } else {
                    snapshot.stick_key_labels[dir.index()].unwrap_or("--")
                };
                paint_keycap_pill(
                    ui.painter(),
                    Pos2::new(rect.right() - 10.0, rect.center().y),
                    key_text,
                    24.0,
                    true,
                    false,
                );
                if resp.clicked() {
                    if armed {
                        *capture = None;
                        actions.push(ControlsAction::CancelCapture);
                    } else {
                        let next = Capture::Key(BindTarget::Stick(dir));
                        *capture = Some(next);
                        actions.push(ControlsAction::ArmCapture(next));
                    }
                }
                if resp.secondary_clicked() {
                    *capture = None;
                    actions.push(ControlsAction::ClearKeyBind(BindTarget::Stick(dir)));
                }
            }
        });
        ui.add_space(4.0);
    }
}

fn draw_action_legend_bar(
    ui: &mut Ui,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &ControlsInspectorState,
    capture: Option<Capture>,
) {
    let profile = if state.edit_mode == InputEditMode::Keys {
        ControllerProfile::Keyboard
    } else {
        snapshot.active_port().effective_profile
    };
    let (confirm, clear, rumble, switch_port, back) = profile.action_legend_caps();

    egui::Frame::new()
        .fill(CARD_BG)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(12, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if capture.is_some() {
                    paint_legend_item(ui, profile, back, "Cancel", Some(ALERT));
                    ui.add_space(6.0);
                    paint_legend_item(ui, profile, clear, "Clear", Some(BUILDING));
                } else {
                    paint_legend_item(ui, profile, confirm, "Rebind", Some(READY));
                    ui.add_space(4.0);
                    paint_legend_item(ui, profile, clear, "Clear", None);
                    ui.add_space(4.0);
                    paint_legend_item(ui, profile, rumble, "Test Rumble", Some(BUILDING));
                    ui.add_space(4.0);
                    paint_legend_item(ui, profile, switch_port, "Switch Port", None);
                    ui.add_space(4.0);
                    paint_legend_item(ui, profile, back, "Back", Some(ALERT));
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let scope_summary = match (snapshot.scope, snapshot.game_title) {
                        (ControlScope::PerGame, Some(title)) if !title.is_empty() => {
                            format!("Scope: This Game ({title}) · Auto-saved")
                        }
                        (ControlScope::PerGame, _) => "Scope: This Game · Auto-saved".to_owned(),
                        (ControlScope::Global, _) => {
                            "Scope: All Games (Default) · Auto-saved".to_owned()
                        }
                    };
                    ui.label(
                        RichText::new(scope_summary)
                            .font(ui_regular(11.5))
                            .color(TEXT_MUTED),
                    );
                });
            });
        });
}

fn section_row_header(ui: &mut Ui, pane_w: f32, title: &str, right_hint: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(pane_w, 18.0), Sense::hover());
    let painter = ui.painter();
    painter.text(
        Pos2::new(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        title,
        ui_semibold(13.0),
        TEXT,
    );
    if !right_hint.is_empty() {
        painter.text(
            Pos2::new(rect.right() - 2.0, rect.center().y),
            Align2::RIGHT_CENTER,
            right_hint,
            ui_regular(11.0),
            TEXT_MUTED,
        );
    }
    ui.add_space(4.0);
}

fn inline_text_action(ui: &mut Ui, label: &str, color: Color32) -> egui::Response {
    let resp = ui.add(
        egui::Button::new(RichText::new(label).font(ui_medium(11.0)).color(color))
            .frame(false)
            .min_size(Vec2::new(0.0, 20.0)),
    );
    paint_focus_ring_with_radius(ui, &resp, 4);
    resp
}

fn panel_card() -> egui::Frame {
    egui::Frame::new()
        .fill(CARD_BG)
        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(egui::Margin::same(9))
}

fn format_stick_keys_summary(labels: &[Option<&str>; 4]) -> String {
    if labels == &[Some("W"), Some("S"), Some("A"), Some("D")] {
        return "WASD".to_owned();
    }
    let parts: Vec<&str> = labels.iter().filter_map(|l| *l).collect();
    if parts.is_empty() {
        "Unbound".to_owned()
    } else if parts.len() == 4 && parts.iter().all(|s| s.len() == 1) {
        parts.concat()
    } else {
        parts.join("/")
    }
}

fn format_dpad_keys_summary(bindings: &[BindingRowData<'_>; 14]) -> String {
    let labels = [
        bindings[N64Button::DUp.index()].key_label,
        bindings[N64Button::DDown.index()].key_label,
        bindings[N64Button::DLeft.index()].key_label,
        bindings[N64Button::DRight.index()].key_label,
    ];
    if labels == [Some("Up"), Some("Down"), Some("Left"), Some("Right")]
        || labels == [Some("ArrowUp"), Some("ArrowDown"), Some("ArrowLeft"), Some("ArrowRight")]
    {
        return "Arrows".to_owned();
    }
    if labels == [Some("T"), Some("G"), Some("F"), Some("H")] {
        return "TFGH".to_owned();
    }
    let parts: Vec<&str> = labels.iter().filter_map(|l| *l).collect();
    if parts.is_empty() {
        "Unbound".to_owned()
    } else {
        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controls::model::{CustomPresetSummary, PhysicalButton, PortControlsStatus};
    use crate::couch::focus::FocusZoneId;
    use crate::couch::theme::apply_couch_theme;

    fn sample_inspector_snapshot<'a>(
        custom_presets: &'a [CustomPresetSummary<'a>],
    ) -> ControlsInspectorSnapshot<'a> {
        let mut bindings: [BindingRowData<'a>; 14] =
            std::array::from_fn(|i| BindingRowData::empty(N64Button::ALL[i]));
        bindings[N64Button::A.index()] = BindingRowData {
            button: N64Button::A,
            key_label: Some("X"),
            pad_button: Some(PhysicalButton::South),
            pad_fallback_label: None,
        };
        bindings[N64Button::B.index()] = BindingRowData {
            button: N64Button::B,
            key_label: Some("Z"),
            pad_button: Some(PhysicalButton::West),
            pad_fallback_label: None,
        };
        bindings[N64Button::Start.index()] = BindingRowData {
            button: N64Button::Start,
            key_label: Some("Enter"),
            pad_button: Some(PhysicalButton::Start),
            pad_fallback_label: None,
        };
        bindings[N64Button::Z.index()] = BindingRowData {
            button: N64Button::Z,
            key_label: Some("LShift"),
            pad_button: Some(PhysicalButton::LeftTrigger),
            pad_fallback_label: None,
        };
        bindings[N64Button::L.index()] = BindingRowData {
            button: N64Button::L,
            key_label: Some("Q"),
            pad_button: Some(PhysicalButton::LeftBumper),
            pad_fallback_label: None,
        };
        bindings[N64Button::R.index()] = BindingRowData {
            button: N64Button::R,
            key_label: Some("E"),
            pad_button: Some(PhysicalButton::RightBumper),
            pad_fallback_label: None,
        };
        bindings[N64Button::CUp.index()] = BindingRowData {
            button: N64Button::CUp,
            key_label: Some("I"),
            pad_button: Some(PhysicalButton::RightStickUp),
            pad_fallback_label: Some("RS Up"),
        };
        bindings[N64Button::CDown.index()] = BindingRowData {
            button: N64Button::CDown,
            key_label: Some("K"),
            pad_button: Some(PhysicalButton::RightStickDown),
            pad_fallback_label: Some("RS Dn"),
        };
        bindings[N64Button::CLeft.index()] = BindingRowData {
            button: N64Button::CLeft,
            key_label: Some("J"),
            pad_button: Some(PhysicalButton::LeftBumper), // Intentional conflict with L!
            pad_fallback_label: None,
        };
        bindings[N64Button::CRight.index()] = BindingRowData {
            button: N64Button::CRight,
            key_label: Some("L"),
            pad_button: Some(PhysicalButton::RightStickRight),
            pad_fallback_label: Some("RS Rt"),
        };

        ControlsInspectorSnapshot {
            selected_port: 1,
            ports: [
                PortControlsStatus {
                    port: 1,
                    connected: true,
                    device_name: Some("Xbox Wireless Controller"),
                    detected_profile: ControllerProfile::Xbox,
                    effective_profile: ControllerProfile::Xbox,
                    profile_is_auto: true,
                    rumble_ready: true,
                    guest_motor_active: false,
                    test_rumble_active: false,
                },
                PortControlsStatus {
                    port: 2,
                    ..Default::default()
                },
                PortControlsStatus {
                    port: 3,
                    ..Default::default()
                },
                PortControlsStatus {
                    port: 4,
                    ..Default::default()
                },
            ],
            scope: ControlScope::PerGame,
            game_title: Some("Test Title"),
            can_use_per_game: true,
            has_game_override: true,
            active_preset_id: BuiltInPreset::DualStickShooter.id(),
            custom_presets,
            bindings,
            stick_key_labels: [Some("W"), Some("S"), Some("A"), Some("D")],
            raw_stick: (-0.42, 0.64),
            n64_stick: (-34, 51),
            raw_right_stick: (0.0, 0.0),
            live_n64_buttons: 0,
            live_physical_buttons: 0,
            deadzone: 0.14,
            octagonal_gate: true,
            calibration: StickCalibration::Hidden,
            pak_choice: P1AccessoryChoice::RumblePak,
            pak_active: P1AccessoryChoice::RumblePak,
            pak_restart_required: false,
            pak_locked_reason: None,
            rumble_enabled: true,
            right_stick_threshold_percent: 50,
            status_notice: None,
        }
    }

    #[test]
    fn split_inspector_renders_bridge_conflicts_presets_and_focus_zone() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let custom = [CustomPresetSummary {
            id: "my-shooter",
            name: "My Shooter",
            bind_count: 14,
            subtitle: "Custom · 14 binds",
        }];
        let snap = sample_inspector_snapshot(&custom);
        let mut state = ControlsInspectorState::default();
        let mut capture = Some(Capture::Pad(N64Button::CUp));
        let mut actions = Vec::new();
        let mut zone = FocusZone::new(FocusZoneId::CONTROLLERS);

        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_controls_inspector(
                    ui,
                    &snap,
                    &mut state,
                    &mut capture,
                    ControlsInspectorMode::CouchScreen,
                    None,
                    Some(&mut zone),
                    &mut actions,
                );
            });
        });
        out.textures_delta.clear();
        assert!(!out.shapes.is_empty());
        assert!(
            zone.len() >= 25,
            "expected rich focusable controls in FocusZone, got {}",
            zone.len()
        );
    }

    #[test]
    fn split_inspector_interactive_clicks_emit_port_scope_preset_rebind_and_rumble_actions() {
        fn find_text(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<Pos2> {
            fn walk(shape: &egui::epaint::Shape, needle: &str) -> Option<Pos2> {
                match shape {
                    egui::epaint::Shape::Text(t) if t.galley.text().trim() == needle => {
                        Some(Rect::from_min_size(t.pos, t.galley.size()).center())
                    }
                    egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|c| walk(&c.shape, needle))
        }

        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let custom = [CustomPresetSummary {
            id: "my-shooter",
            name: "My Shooter",
            bind_count: 14,
            subtitle: "Custom · 14 binds",
        }];
        let snap = sample_inspector_snapshot(&custom);
        let mut state = ControlsInspectorState::default();
        let mut capture = None;

        let run_pass = |ctx: &egui::Context,
                        state: &mut ControlsInspectorState,
                        capture: &mut Option<Capture>,
                        events: Vec<egui::Event>| {
            let mut actions = Vec::new();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 760.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        &snap,
                        state,
                        capture,
                        ControlsInspectorMode::CouchScreen,
                        None,
                        None,
                        &mut actions,
                    );
                });
            });
            out.textures_delta.clear();
            (out.shapes, actions)
        };

        let click_at = |ctx: &egui::Context,
                        state: &mut ControlsInspectorState,
                        capture: &mut Option<Capture>,
                        pos: Pos2| {
            let evs = |pressed| {
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
            };
            let _ = run_pass(ctx, state, capture, evs(true));
            let (_, actions) = run_pass(ctx, state, capture, evs(false));
            actions
        };

        let (shapes, _) = run_pass(&ctx, &mut state, &mut capture, Vec::new());

        // 1. Port switcher P2
        let p2 = find_text(&shapes, "P2").expect("P2 button");
        let actions = click_at(&ctx, &mut state, &mut capture, p2);
        assert!(actions.contains(&ControlsAction::SelectPort(2)), "{actions:?}");

        // 2. Scope toggle All Games (Default)
        let scope = find_text(&shapes, "All Games (Default)").expect("scope toggle");
        let actions = click_at(&ctx, &mut state, &mut capture, scope);
        assert!(
            actions.contains(&ControlsAction::SetScope(ControlScope::Global)),
            "{actions:?}"
        );

        // 3. Built-in preset selection ("Modern")
        let modern = find_text(&shapes, "Modern").expect("Modern preset");
        let actions = click_at(&ctx, &mut state, &mut capture, modern);
        assert!(
            actions.contains(&ControlsAction::SelectPreset("modern".to_owned())),
            "{actions:?}"
        );

        // 4. Test Rumble
        let rumble = find_text(&shapes, "Test Rumble").expect("Test Rumble button");
        let actions = click_at(&ctx, &mut state, &mut capture, rumble);
        assert!(
            actions.contains(&ControlsAction::TestRumble { port: 1 }),
            "{actions:?}"
        );

        // 5. Clicking a binding row ("A Button") arms Capture::Pad(N64Button::A)
        let a_row = find_text(&shapes, "A Button").expect("A Button row");
        let actions = click_at(&ctx, &mut state, &mut capture, a_row);
        assert_eq!(capture, Some(Capture::Pad(N64Button::A)));
        assert!(
            actions.contains(&ControlsAction::ArmCapture(Capture::Pad(N64Button::A))),
            "{actions:?}"
        );
    }
}

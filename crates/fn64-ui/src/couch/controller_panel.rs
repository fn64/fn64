//! Floating Quick Drawer — Controllers & Paks studio panel.
//!
//! Renders the controller preset picker (`Classic 6-Button` /
//! `Modern Dual-Stick` / `Keyboard`), live octagonal-gate stick visualizer
//! reusing [`N64_OCTAGON_DIAGONAL_RATIO`], deadzone stepper (`5%..=25%`),
//! interactive button remapper with warm amber listening state, Port 1 Pak
//! selector, Host Haptics toggle + `Test Rumble`, P1–P4 status bar, and
//! single-device-pure glyph hints.

use egui::{
    Align2, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Shape, Stroke, StrokeKind, Ui,
    Vec2,
};

use super::focus::{FocusGraph, FocusZone, FocusZoneId};
#[cfg(test)]
use super::glyphs::{draw_footer_hint_bar, UiAction, UiActionHint};
use super::model::{
    AccessoriesState, ControllerFamily, ControllerPreset, ControllerStudioState, CouchCommand,
    GameSnapshot, InputGlyphSet, LivePadPreview, P1AccessoryChoice, PortAccessoryStatus,
    PortHapticCapability, RemapListeningState, StickCalibrationUiState,
};
use super::theme::{
    mono_medium, mono_semibold, ui_medium, ui_regular, ui_semibold, BUILDING, CANVAS, CTA_BG,
    CTA_FG, FOCUS_RING, FORM_RADIUS_CONTROL, FORM_RADIUS_PILL, FORM_RADIUS_TRACK, HAIRLINE,
    HAIRLINE_STRONG, RAIL_CARD_BG, RAIL_CARD_HOVER, RAISED, READY, SURFACE, SURFACE_ELEVATED,
    TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{
    card_frame, form_compact_button, form_disclosure, form_segmented, form_toggle_row, hline,
    paint_focus_ring, paint_focus_ring_with_radius, status_dot, FormSegmentedOptions,
    FormToggleOptions,
};
use crate::controls::model::{visible_couch_presets_for_profile, ControllerProfile};
use crate::input_visualizer::{N64_OCTAGON_DIAGONAL_RATIO, N64_STICK_VISUAL_SCALE};
use crate::model::N64Button;

const DEADZONE_MIN_PERCENT: u8 = 5;
const DEADZONE_MAX_PERCENT: u8 = 25;

/// Primary remappable buttons surfaced in the 2-column remapper grid.
const PRIMARY_REMAP_BUTTONS: [N64Button; 10] = [
    N64Button::A,
    N64Button::B,
    N64Button::Z,
    N64Button::Start,
    N64Button::L,
    N64Button::R,
    N64Button::CUp,
    N64Button::CDown,
    N64Button::CLeft,
    N64Button::CRight,
];

/// D-Pad buttons tucked inside the `All 14 bindings & Mouse routing` disclosure.
const DPAD_REMAP_BUTTONS: [N64Button; 4] = [
    N64Button::DUp,
    N64Button::DDown,
    N64Button::DLeft,
    N64Button::DRight,
];

/// Render the Controllers & Paks sub-view and register every interactive control
/// into `focus_graph` under [`FocusZoneId::CONTROLLERS`].
pub fn draw_with_focus(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    commands: &mut Vec<CouchCommand>,
    focus_graph: &mut FocusGraph,
) {
    let mut zone = FocusZone::new(FocusZoneId::CONTROLLERS);
    draw_inner(ui, snapshot, commands, &mut zone);
    focus_graph.register_zone(zone);
}

fn resolved_studio<'a>(snapshot: &'a GameSnapshot<'a>) -> ControllerStudioState<'a> {
    if let Some(studio) = snapshot.controller_studio {
        return studio;
    }
    let p1 = snapshot.accessories.as_ref().map(|acc| acc.ports[0]);
    let connected = p1.is_some_and(|p| p.gamepad_connected);
    let device_name = p1
        .and_then(|p| p.device_name)
        .unwrap_or(if connected { "Gamepad" } else { "Keyboard" });
    let family = match snapshot.glyph_set {
        InputGlyphSet::ClassicSixButton => ControllerFamily::ClassicSixButton,
        InputGlyphSet::ShapeButtons => ControllerFamily::ShapeButtons,
        InputGlyphSet::StandardAbxy => ControllerFamily::StandardAbxy,
        InputGlyphSet::KeyboardMouse => {
            if connected {
                ControllerFamily::Generic
            } else {
                ControllerFamily::Unknown
            }
        }
    };
    let active_preset = match family {
        ControllerFamily::ClassicSixButton => ControllerPreset::ClassicSixButton,
        ControllerFamily::Unknown => ControllerPreset::Keyboard,
        _ => ControllerPreset::ModernDualStick,
    };
    ControllerStudioState {
        selected_port: 1,
        pad_preview: LivePadPreview {
            device_name,
            family,
            connected,
            preset: active_preset,
            raw_stick_x: 0.0,
            raw_stick_y: 0.0,
            n64_stick_x: 0,
            n64_stick_y: 0,
            buttons_mask: 0,
        },
        active_preset,
        deadzone_percent: 15,
        calibration: StickCalibrationUiState::Idle,
        has_custom_calibration: false,
        remap_listening: None,
        bindings: &[],
        rumble_enabled: true,
        ptt_key_label: "V",
        ptt_gamepad_label: "Off",
        ptt_listening_keyboard: false,
        ptt_listening_gamepad: false,
        glyph_set: snapshot.glyph_set,
    }
}

fn draw_inner(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    let studio = resolved_studio(snapshot);
    let glyph_set = studio.glyph_set;
    let active_port = studio.active_port();

    // 0. Unified Port 1..4 Selector with inline connection & rumble status dots
    // (replaces the old redundant bottom P1-P4 status bar).
    section_heading(ui, "CONTROLLER PORT");
    let default_acc = AccessoriesState::default();
    let accessories = snapshot.accessories.as_ref().unwrap_or(&default_acc);
    draw_port_selector(
        ui,
        &accessories.ports,
        active_port,
        studio.pad_preview.connected,
        commands,
        zone,
    );
    ui.add_space(10.0);

    // 1. Device Header Card + Per-Game profile toggle.
    draw_device_header(ui, &studio, snapshot, commands, zone);
    ui.add_space(10.0);

    // 2. Profile-aware Layout Preset Picker (hides dual-stick presets on NSO N64 pads).
    let profile = ControllerProfile::from_controller_family(studio.pad_preview.family);
    section_heading(ui, "LAYOUT PRESET");
    draw_preset_picker(ui, profile, studio.active_preset, commands, zone);
    ui.add_space(10.0);

    // 3. Octagonal Stick Calibration Card (144x144 canvas + readout + Deadzone stepper).
    section_heading(ui, "OCTAGONAL STICK CALIBRATION");
    draw_stick_calibration_card(ui, &studio, commands, zone);
    ui.add_space(10.0);

    // 4. Interactive Button Remapper + All 14 bindings & Mouse routing disclosure.
    section_heading(ui, "BUTTON REMAPPER");
    draw_button_remapper(ui, &studio, snapshot, glyph_set, commands, zone);
    ui.add_space(10.0);

    // 4b. Bindable Push-to-Talk key / button for mid-game room voice chat.
    section_heading(ui, "PUSH-TO-TALK (VOICE)");
    draw_ptt_binding_card(ui, &studio, commands, zone);
    ui.add_space(10.0);

    // 5. Port 1 Pak & Rumble + P1-P4 status bar + Pak backups.
    section_heading(ui, "PORT 1 PAK & RUMBLE");
    draw_pak_and_rumble(ui, &studio, snapshot, commands, zone);
}

#[cfg(test)]
pub(super) fn draw_footer(ui: &mut Ui, snapshot: &GameSnapshot<'_>) {
    let glyph_set = resolved_studio(snapshot).glyph_set;
    let hints = [
        UiActionHint::new(UiAction::Navigate, "Navigate"),
        UiActionHint::new(UiAction::Select, "Rebind"),
        UiActionHint::new(UiAction::Back, "Back"),
    ];
    draw_footer_hint_bar(ui, glyph_set, &hints);
}

fn section_heading(ui: &mut Ui, title: &str) {
    ui.label(
        RichText::new(title)
            .font(ui_semibold(10.5))
            .color(TEXT_MUTED),
    );
    ui.add_space(4.0);
}

fn draw_device_header(
    ui: &mut Ui,
    studio: &ControllerStudioState<'_>,
    snapshot: &GameSnapshot<'_>,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    let preview = studio.pad_preview;
    let active_port = studio.active_port();
    let device_name = if preview.device_name.is_empty() {
        preview.family.label()
    } else {
        preview.device_name
    };
    let subtitle = if studio.has_custom_calibration && active_port == 1 {
        format!("Port {active_port} / {}\nCalibrated", preview.family.label())
    } else {
        format!("Port {active_port} / {}", preview.family.label())
    };
    let dot_color = if preview.connected { READY } else { TEXT_MUTED };

    card_frame().show(ui, |ui| {
        let avail_w = ui.available_width();
        ui.set_width(avail_w);
        ui.set_max_width(avail_w);
        let badge_reserve = if snapshot.controls.is_some() { 76.0 } else { 0.0 };
        let left_w = (avail_w - badge_reserve - 22.0).max(96.0);
        ui.horizontal(|ui| {
            status_dot(ui, dot_color);
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_max_width(left_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.add(
                        egui::Label::new(
                            RichText::new(device_name).font(ui_semibold(13.5)).color(TEXT),
                        )
                        .truncate(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(subtitle)
                                .font(ui_regular(11.5))
                                .color(TEXT_MUTED),
                        )
                        .wrap(),
                    );
                },
            );

            if let Some(controls) = snapshot.controls {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let active = controls.per_game_profile;
                    let fill = if active { RAISED } else { SURFACE_ELEVATED };
                    let stroke = if active {
                        Stroke::new(1.0, FOCUS_RING)
                    } else {
                        Stroke::new(1.0, HAIRLINE_STRONG)
                    };
                    let btn = egui::Button::new(
                        RichText::new("Per-Game")
                            .font(if active { ui_semibold(11.0) } else { ui_medium(11.0) })
                            .color(if active { TEXT } else { TEXT_SECONDARY }),
                    )
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(CornerRadius::same(7));
                    let resp = ui.add_enabled(controls.can_use_per_game, btn);
                    paint_focus_ring(ui, &resp);
                    zone.register_enabled(resp.id, controls.can_use_per_game);
                    if resp.clicked() {
                        commands.push(CouchCommand::SetPerGameInputProfile(!active));
                    }
                });
            }
        });
    });
}

fn draw_port_selector(
    ui: &mut Ui,
    ports: &[PortAccessoryStatus<'_>; 4],
    selected_port: u8,
    selected_studio_connected: bool,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    let gap = 4.0;
    let inset = 3.0;
    let pill_h = 30.0;
    egui::Frame::new()
        .fill(RAIL_CARD_BG)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(FORM_RADIUS_TRACK))
        .inner_margin(egui::Margin::same(inset as i8))
        .show(ui, |ui| {
            let inner_w = (ui.available_width() - 2.0).max(160.0);
            ui.set_width(inner_w);
            let cell_w = ((inner_w - gap * 3.0) * 0.25).floor().max(40.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (idx, port) in ports.iter().enumerate() {
                    let port_num = (idx + 1) as u8;
                    let active = port_num == selected_port;
                    let connected = if active {
                        port.gamepad_connected || port.guest_connected || selected_studio_connected
                    } else {
                        port.gamepad_connected || port.guest_connected
                    };
                    let (rect, resp) = ui.allocate_exact_size(
                        Vec2::new(cell_w, pill_h),
                        Sense::CLICK | Sense::FOCUSABLE,
                    );
                    if resp.gained_focus() {
                        resp.scroll_to_me(None);
                    }
                    zone.register_with_rect(resp.id, rect);

                    let fill = if active {
                        CTA_BG
                    } else if resp.hovered() {
                        RAIL_CARD_HOVER
                    } else {
                        Color32::TRANSPARENT
                    };
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(FORM_RADIUS_PILL), fill);
                    paint_focus_ring_with_radius(ui, &resp, FORM_RADIUS_PILL);

                    let label = format!("Port {port_num}");
                    let text_color = if active {
                        CTA_FG
                    } else if connected {
                        TEXT_SECONDARY
                    } else {
                        TEXT_MUTED
                    };
                    let font = if active {
                        ui_semibold(11.5)
                    } else {
                        ui_medium(11.5)
                    };
                    let galley = ui.painter().layout_no_wrap(label, font, text_color);
                    let dot_r = 2.8;
                    let dot_gap = 5.0;
                    let total_w = galley.size().x + dot_gap + dot_r * 2.0;
                    let start_x = (rect.center().x - total_w * 0.5).max(rect.left() + 4.0);
                    let dot_color = if port.guest_motor_active {
                        BUILDING
                    } else if connected {
                        READY
                    } else if active {
                        Color32::from_rgb(0x6C, 0x73, 0x84)
                    } else {
                        TEXT_MUTED
                    };
                    ui.painter().circle_filled(
                        Pos2::new(start_x + dot_r, rect.center().y),
                        dot_r,
                        dot_color,
                    );
                    ui.painter().galley(
                        Pos2::new(
                            start_x + dot_r * 2.0 + dot_gap,
                            rect.center().y - galley.size().y * 0.5,
                        ),
                        galley,
                        text_color,
                    );

                    let tip = match port.device_name {
                        Some(name) => {
                            format!("Port {port_num}: {name} ({})", port.host_haptics.label())
                        }
                        None if connected => format!("Port {port_num}: Connected"),
                        None => format!(
                            "Port {port_num}: Disconnected ({})",
                            PortHapticCapability::NoGamepad.label()
                        ),
                    };
                    let activated = resp.clicked()
                        || (resp.has_focus()
                            && ui.input(|i| {
                                i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter)
                            }));
                    let _ = resp.on_hover_text(tip);
                    if activated && !active {
                        commands.push(CouchCommand::SelectControllerPort(port_num));
                    }
                }
            });
        });
}

fn draw_preset_picker(
    ui: &mut Ui,
    profile: ControllerProfile,
    active_preset: ControllerPreset,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    // Pass the true stored `active_preset` (never a clamped fallback) so when a
    // hidden dual-stick preset is stored on an NSO N64 pad, clicking "Original N64"
    // is not suppressed as already-active and emits SelectControllerPreset(ClassicSixButton).
    let choices = visible_couch_presets_for_profile(profile);
    if let Some(picked) = form_segmented(
        ui,
        "ctrl-layout-preset",
        active_preset,
        choices,
        FormSegmentedOptions::full_width().with_height(30.0),
        Some(zone),
    ) {
        commands.push(CouchCommand::SelectControllerPreset(picked));
    }
}

fn draw_stick_calibration_card(
    ui: &mut Ui,
    studio: &ControllerStudioState<'_>,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    let dz = studio
        .deadzone_percent
        .clamp(DEADZONE_MIN_PERCENT, DEADZONE_MAX_PERCENT);
    let preview = studio.pad_preview;

    card_frame().show(ui, |ui| {
        let avail_w = ui.available_width();
        ui.set_width(avail_w);
        ui.set_max_width(avail_w);
        let canvas_side = (avail_w * 0.37).clamp(96.0, 124.0);
        let right_w = (avail_w - canvas_side - 12.0).max(110.0);

        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            paint_octagonal_stick_canvas(ui, canvas_side, &preview, dz, studio.calibration);

            ui.allocate_ui_with_layout(
                Vec2::new(right_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_max_width(right_w);
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.label(
                        RichText::new(format!(
                            "X:{:+04}  Y:{:+04}",
                            preview.n64_stick_x, preview.n64_stick_y
                        ))
                        .font(mono_semibold(12.5))
                        .color(TEXT),
                    );
                    let gate_caption = match studio.calibration {
                        StickCalibrationUiState::Idle => {
                            if studio.has_custom_calibration {
                                "Custom Octagon / ±80".to_owned()
                            } else {
                                "Octagonal / ±80".to_owned()
                            }
                        }
                        StickCalibrationUiState::Sweeping { progress_percent } => {
                            format!("Rotate stick 360° ({progress_percent}%)")
                        }
                    };
                    ui.label(
                        RichText::new(gate_caption)
                            .font(ui_regular(11.0))
                            .color(match studio.calibration {
                                StickCalibrationUiState::Idle => TEXT_MUTED,
                                StickCalibrationUiState::Sweeping { .. } => BUILDING,
                            }),
                    );

                    ui.add_space(4.0);
                    let cal_label = match studio.calibration {
                        StickCalibrationUiState::Idle => "Calibrate Stick...",
                        StickCalibrationUiState::Sweeping { .. } => "Calibrating...",
                    };
                    let cal_enabled = matches!(studio.calibration, StickCalibrationUiState::Idle);
                    let cal_resp = ui
                        .add_enabled_ui(cal_enabled, |ui| {
                            ui.add(
                                egui::Button::new(
                                    RichText::new(cal_label)
                                        .font(ui_medium(12.0))
                                        .color(if cal_enabled { TEXT } else { TEXT_MUTED }),
                                )
                                .fill(SURFACE_ELEVATED)
                                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                                .corner_radius(CornerRadius::same(FORM_RADIUS_CONTROL))
                                .min_size(Vec2::new(right_w, 30.0)),
                            )
                        })
                        .inner;
                    paint_focus_ring_with_radius(ui, &cal_resp, FORM_RADIUS_CONTROL);
                    zone.register_enabled_with_rect(cal_resp.id, cal_enabled, cal_resp.rect);
                    if cal_resp.clicked() {
                        commands.push(CouchCommand::BeginStickCalibration);
                    }

                    let reset_resp = ui.add(
                        egui::Button::new(
                            RichText::new("Reset").font(ui_medium(12.0)).color(TEXT),
                        )
                        .fill(SURFACE_ELEVATED)
                        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                        .corner_radius(CornerRadius::same(FORM_RADIUS_CONTROL))
                        .min_size(Vec2::new(right_w, 30.0)),
                    );
                    paint_focus_ring_with_radius(ui, &reset_resp, FORM_RADIUS_CONTROL);
                    zone.register_with_rect(reset_resp.id, reset_resp.rect);
                    if reset_resp.clicked() {
                        commands.push(CouchCommand::ResetStickCalibration);
                    }
                },
            );
        });

        ui.add_space(8.0);
        let dz_label = format!("{dz}%");
        let can_dec = dz > DEADZONE_MIN_PERCENT;
        let can_inc = dz < DEADZONE_MAX_PERCENT;
        egui::Frame::new()
            .fill(SURFACE_ELEVATED)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(12, 7))
            .show(ui, |ui| {
                let row_w = ui.available_width();
                ui.set_width(row_w);
                ui.set_max_width(row_w);
                ui.allocate_ui_with_layout(
                    Vec2::new(row_w, 32.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(RichText::new("Deadzone").font(ui_medium(13.0)).color(TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let plus = ui.add_enabled(
                                can_inc,
                                egui::Button::new(
                                    RichText::new("+").font(mono_medium(14.0)).color(TEXT),
                                )
                                .fill(RAISED)
                                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                                .corner_radius(CornerRadius::same(FORM_RADIUS_CONTROL))
                                .min_size(Vec2::splat(32.0)),
                            );
                            let (val_rect, _) =
                                ui.allocate_exact_size(Vec2::new(40.0, 32.0), Sense::hover());
                            ui.painter().text(
                                val_rect.center(),
                                Align2::CENTER_CENTER,
                                &dz_label,
                                mono_medium(12.5),
                                TEXT,
                            );
                            let minus = ui.add_enabled(
                                can_dec,
                                egui::Button::new(
                                    RichText::new("-").font(mono_medium(14.0)).color(TEXT),
                                )
                                .fill(RAISED)
                                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                                .corner_radius(CornerRadius::same(FORM_RADIUS_CONTROL))
                                .min_size(Vec2::splat(32.0)),
                            );
                            paint_focus_ring_with_radius(ui, &minus, FORM_RADIUS_CONTROL);
                            paint_focus_ring_with_radius(ui, &plus, FORM_RADIUS_CONTROL);
                            zone.register_enabled_with_rect(minus.id, can_dec, minus.rect);
                            zone.register_enabled_with_rect(plus.id, can_inc, plus.rect);
                            if minus.clicked() {
                                let next = dz.saturating_sub(1).max(DEADZONE_MIN_PERCENT);
                                if next != dz {
                                    commands.push(CouchCommand::SetStickDeadzonePercent(next));
                                }
                            }
                            if plus.clicked() {
                                let next = dz.saturating_add(1).min(DEADZONE_MAX_PERCENT);
                                if next != dz {
                                    commands.push(CouchCommand::SetStickDeadzonePercent(next));
                                }
                            }
                        });
                    },
                );
            });
    });
}

/// Paint the embedded octagonal-gate stick visualizer reusing
/// [`N64_OCTAGON_DIAGONAL_RATIO`] (`0.85`).
fn paint_octagonal_stick_canvas(
    ui: &mut Ui,
    side: f32,
    preview: &LivePadPreview<'_>,
    deadzone_percent: u8,
    calibration: StickCalibrationUiState,
) {
    let (rect, _resp) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
    let painter = ui.painter();

    painter.rect(
        rect,
        CornerRadius::same(10),
        CANVAS,
        Stroke::new(1.0, HAIRLINE),
        StrokeKind::Inside,
    );

    let center = rect.center();
    let radius = side * 0.39;
    let d = radius * N64_OCTAGON_DIAGONAL_RATIO;

    // Outer raw circular reference ring.
    painter.circle_stroke(center, radius, Stroke::new(1.0, HAIRLINE));

    // Authentic 8-vertex N64 octagonal gate polygon.
    let vertices = vec![
        center + Vec2::new(0.0, -radius),
        center + Vec2::new(d, -d),
        center + Vec2::new(radius, 0.0),
        center + Vec2::new(d, d),
        center + Vec2::new(0.0, radius),
        center + Vec2::new(-d, d),
        center + Vec2::new(-radius, 0.0),
        center + Vec2::new(-d, -d),
    ];
    let gate_stroke = match calibration {
        StickCalibrationUiState::Idle => Stroke::new(1.25, TEXT_MUTED),
        StickCalibrationUiState::Sweeping { .. } => Stroke::new(1.5, BUILDING),
    };
    painter.add(Shape::convex_polygon(
        vertices.clone(),
        SURFACE_ELEVATED,
        gate_stroke,
    ));

    // Subtle radial spokes to each octagonal vertex.
    for &vertex in &vertices {
        painter.line_segment([center, vertex], Stroke::new(0.75, HAIRLINE));
    }

    // Deadzone ring.
    let dz_frac = (f32::from(deadzone_percent) / 100.0).clamp(0.05, 0.25);
    let dz_radius = (radius * dz_frac).max(4.0);
    painter.circle_stroke(center, dz_radius, Stroke::new(1.0, HAIRLINE_STRONG));

    // Optional sweeping progress highlight ring.
    if let StickCalibrationUiState::Sweeping { progress_percent } = calibration {
        let steps = ((usize::from(progress_percent) * 32) / 100).max(1);
        let mut arc = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let angle = -std::f32::consts::FRAC_PI_2
                + (i as f32 / 32.0) * std::f32::consts::TAU;
            arc.push(center + Vec2::new(angle.cos(), angle.sin()) * (radius + 3.0));
        }
        if arc.len() >= 2 {
            painter.add(Shape::line(arc, Stroke::new(2.0, BUILDING)));
        }
    }

    // Raw stick ghost indicator (muted) when non-zero.
    let raw_x = if preview.raw_stick_x.is_finite() {
        preview.raw_stick_x.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let raw_y = if preview.raw_stick_y.is_finite() {
        preview.raw_stick_y.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    if raw_x.abs() > 0.01 || raw_y.abs() > 0.01 {
        let raw_pos = center + Vec2::new(raw_x, -raw_y) * radius;
        painter.circle_filled(raw_pos, 2.5, TEXT_MUTED);
    }

    // Live calibrated N64 deflection vector and tip dot.
    let nx = (f32::from(preview.n64_stick_x) / N64_STICK_VISUAL_SCALE).clamp(-1.0, 1.0);
    let ny = (f32::from(preview.n64_stick_y) / N64_STICK_VISUAL_SCALE).clamp(-1.0, 1.0);
    let tip = center + Vec2::new(nx, -ny) * radius;
    let deflected = preview.n64_stick_x != 0 || preview.n64_stick_y != 0;
    if deflected {
        painter.line_segment([center, tip], Stroke::new(2.2, BUILDING));
        painter.circle(tip, 5.0, BUILDING, Stroke::new(1.5, FOCUS_RING));
    } else {
        painter.circle(center, 4.0, TEXT_SECONDARY, Stroke::new(1.0, CANVAS));
    }
}

fn binding_for<'a>(studio: &ControllerStudioState<'a>, button: N64Button) -> &'a str {
    studio
        .bindings
        .iter()
        .find_map(|&(b, label)| (b == button).then_some(label))
        .unwrap_or("--")
}

fn draw_button_remapper(
    ui: &mut Ui,
    studio: &ControllerStudioState<'_>,
    snapshot: &GameSnapshot<'_>,
    glyph_set: InputGlyphSet,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    // Keyboard Esc cancels an active remap; on gamepad, B must remain bindable
    // so only clicking Cancel or the 5-second timeout cancels listening.
    if studio.remap_listening.is_some()
        && !glyph_set.is_gamepad()
        && ui.input(|i| i.key_pressed(egui::Key::Escape))
    {
        commands.push(CouchCommand::CancelButtonRemap);
    }

    draw_remap_grid(
        ui,
        &PRIMARY_REMAP_BUTTONS,
        studio,
        glyph_set,
        commands,
        zone,
    );

    ui.add_space(6.0);
    let _ = form_disclosure(
        ui,
        "fn64-ctrl-all-bindings",
        "All 14 bindings & Mouse routing",
        None,
        false,
        Some(zone),
        |ui, inner_zone| {
            let mut z = inner_zone;
            if let Some(z_ref) = z.as_deref_mut() {
                draw_remap_grid(ui, &DPAD_REMAP_BUTTONS, studio, glyph_set, commands, z_ref);
            }
            if let Some(controls) = snapshot.controls {
                ui.add_space(8.0);
                super::drawer::draw_controls_body(ui, controls, glyph_set, z, commands);
            }
        },
    );
}

fn draw_remap_grid(
    ui: &mut Ui,
    buttons: &[N64Button],
    studio: &ControllerStudioState<'_>,
    glyph_set: InputGlyphSet,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    let listening = studio.remap_listening;
    let gap = 6.0;
    for pair in buttons.chunks(2) {
        let cell_w = ((ui.available_width() - gap) * 0.5).floor().max(80.0);
        let row_listening = listening.filter(|l| pair.contains(&l.button));
        if pair.len() == 2 {
            let left = pair[0];
            let right = pair[1];
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                draw_remap_cell(
                    ui,
                    left,
                    binding_for(studio, left),
                    listening.is_some_and(|l| l.button == left),
                    glyph_set,
                    cell_w,
                    commands,
                    zone,
                );
                draw_remap_cell(
                    ui,
                    right,
                    binding_for(studio, right),
                    listening.is_some_and(|l| l.button == right),
                    glyph_set,
                    cell_w,
                    commands,
                    zone,
                );
            });
        } else {
            let only = pair[0];
            draw_remap_cell(
                ui,
                only,
                binding_for(studio, only),
                listening.is_some_and(|l| l.button == only),
                glyph_set,
                ui.available_width(),
                commands,
                zone,
            );
        }
        // Keep the 2-column row pairing fixed while listening; render listening
        // prompt + Cancel cleanly underneath the row so neighbors never shift.
        if let Some(active_listen) = row_listening {
            draw_listening_row(ui, active_listen, commands, zone);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_remap_cell(
    ui: &mut Ui,
    button: N64Button,
    bound_label: &str,
    is_listening: bool,
    glyph_set: InputGlyphSet,
    width: f32,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    let size = Vec2::new(width, 32.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::CLICK | Sense::FOCUSABLE);
    zone.register_with_rect(resp.id, rect);

    let fill = if is_listening {
        Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 26)
    } else if resp.hovered() {
        RAISED
    } else {
        SURFACE_ELEVATED
    };
    let stroke = if is_listening {
        Stroke::new(1.5, BUILDING)
    } else if resp.hovered() {
        Stroke::new(1.0, HAIRLINE_STRONG)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };
    ui.painter()
        .rect(rect, CornerRadius::same(8), fill, stroke, StrokeKind::Inside);
    paint_focus_ring_with_radius(ui, &resp, 8);

    ui.painter().text(
        Pos2::new(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        button.label(),
        ui_medium(12.5),
        if is_listening { BUILDING } else { TEXT },
    );

    // Device-pure cap on the right: rounded pill for gamepad, keycap for keyboard.
    // Trim parenthetical alias when narrow so the cap never overlaps the button name.
    let btn_galley = ui.painter().layout_no_wrap(
        button.label().to_owned(),
        ui_medium(12.0),
        TEXT,
    );
    let max_cap_w = (width - btn_galley.size().x - 26.0).max(32.0);
    let cap_pad = if glyph_set.is_gamepad() { 7.0 } else { 5.0 };
    let bound_label = if is_listening {
        "...".to_owned()
    } else {
        bound_label.replace("R-Stick ", "RS ")
    };
    let mut cap_galley = ui
        .painter()
        .layout_no_wrap(bound_label.clone(), mono_medium(10.5), TEXT_SECONDARY);
    if cap_galley.size().x + cap_pad * 2.0 > max_cap_w {
        let compact = bound_label
            .split_once(" (")
            .map(|(short, _)| short.trim().to_owned())
            .unwrap_or_else(|| bound_label.clone());
        cap_galley = ui
            .painter()
            .layout_no_wrap(compact, mono_medium(10.5), TEXT_SECONDARY);
    }
    let cap_w = (cap_galley.size().x + cap_pad * 2.0)
        .max(24.0)
        .min(max_cap_w);
    let cap_rect = Rect::from_center_size(
        Pos2::new(rect.right() - 8.0 - cap_w * 0.5, rect.center().y),
        Vec2::new(cap_w, 20.0),
    );
    let cap_radius = if glyph_set.is_gamepad() { 10 } else { 5 };
    ui.painter().rect(
        cap_rect,
        CornerRadius::same(cap_radius),
        RAISED,
        Stroke::new(1.0, if is_listening { BUILDING } else { HAIRLINE_STRONG }),
        StrokeKind::Inside,
    );
    let text_rect = Align2::CENTER_CENTER.align_size_within_rect(cap_galley.size(), cap_rect);
    ui.painter().galley(
        text_rect.min,
        cap_galley,
        if is_listening { BUILDING } else { TEXT_SECONDARY },
    );

    if resp.clicked() {
        commands.push(CouchCommand::BeginButtonRemap(button));
    }
}

fn draw_listening_row(
    ui: &mut Ui,
    listening: RemapListeningState,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    let tint = Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 26);
    egui::Frame::new()
        .fill(tint)
        .stroke(Stroke::new(1.5, BUILDING))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(listening.button.label())
                        .font(ui_semibold(12.5))
                        .color(BUILDING),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let cancel_resp = ui.add(
                        egui::Button::new(
                            RichText::new("Cancel")
                                .font(ui_medium(11.0))
                                .color(TEXT),
                        )
                        .fill(RAISED)
                        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                        .corner_radius(CornerRadius::same(6)),
                    );
                    paint_focus_ring(ui, &cancel_resp);
                    zone.register(cancel_resp.id);
                    if cancel_resp.clicked() {
                        commands.push(CouchCommand::CancelButtonRemap);
                    }
                    ui.label(
                        RichText::new(format!(
                            "Press any button... ({}s)",
                            listening.remaining_secs
                        ))
                        .font(mono_medium(11.0))
                        .color(BUILDING),
                    );
                });
            });
        });
}

fn draw_ptt_binding_card(
    ui: &mut Ui,
    studio: &ControllerStudioState<'_>,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    let key_label = if studio.ptt_key_label.is_empty() {
        "Off"
    } else {
        studio.ptt_key_label
    };
    let pad_label = if studio.ptt_gamepad_label.is_empty() {
        "Off"
    } else {
        studio.ptt_gamepad_label
    };
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.label(
            RichText::new("Hold in-game to talk in online rooms without opening the drawer.")
                .font(ui_regular(11.5))
                .color(TEXT_MUTED),
        );
        for (label, current, listening, is_gamepad) in [
            ("Keyboard Key", key_label, studio.ptt_listening_keyboard, false),
            ("Gamepad Button", pad_label, studio.ptt_listening_gamepad, true),
        ] {
            let row_w = ui.available_width();
            let row_fill = if listening {
                Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 24)
            } else {
                SURFACE_ELEVATED
            };
            let row_stroke = if listening {
                Stroke::new(1.2, BUILDING)
            } else {
                Stroke::new(1.0, HAIRLINE)
            };
            egui::Frame::new()
                .fill(row_fill)
                .stroke(row_stroke)
                .corner_radius(CornerRadius::same(FORM_RADIUS_CONTROL))
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.set_width((row_w - 22.0).max(120.0));
                    ui.allocate_ui_with_layout(
                        Vec2::new((row_w - 22.0).max(120.0), 26.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new(label)
                                    .font(ui_medium(12.5))
                                    .color(if listening { BUILDING } else { TEXT }),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if listening {
                                        let cancel =
                                            form_compact_button(ui, "Cancel", 26.0, false);
                                        zone.register_with_rect(cancel.id, cancel.rect);
                                        if cancel.clicked() {
                                            commands.push(CouchCommand::CancelButtonRemap);
                                        }
                                        ui.label(
                                            RichText::new(if is_gamepad {
                                                "Press button..."
                                            } else {
                                                "Press key..."
                                            })
                                            .font(mono_medium(11.0))
                                            .color(BUILDING),
                                        );
                                    } else {
                                        if current != "Off" {
                                            let clear = ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("x")
                                                            .font(mono_medium(11.0))
                                                            .color(TEXT_MUTED),
                                                    )
                                                    .fill(SURFACE)
                                                    .stroke(Stroke::new(1.0, HAIRLINE))
                                                    .corner_radius(CornerRadius::same(5))
                                                    .min_size(Vec2::new(22.0, 22.0)),
                                                )
                                                .on_hover_text("Clear binding");
                                            paint_focus_ring_with_radius(ui, &clear, 5);
                                            zone.register_with_rect(clear.id, clear.rect);
                                            if clear.clicked() {
                                                commands.push(CouchCommand::ClearPttBinding {
                                                    gamepad: is_gamepad,
                                                });
                                            }
                                        }
                                        let cap_radius = if is_gamepad { 10 } else { 5 };
                                        let rebind = ui.add(
                                            egui::Button::new(
                                                RichText::new(current)
                                                    .font(mono_medium(11.0))
                                                    .color(if current == "Off" {
                                                        TEXT_MUTED
                                                    } else {
                                                        TEXT
                                                    }),
                                            )
                                            .fill(RAISED)
                                            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                                            .corner_radius(CornerRadius::same(cap_radius))
                                            .min_size(Vec2::new(34.0, 22.0)),
                                        );
                                        paint_focus_ring_with_radius(ui, &rebind, cap_radius);
                                        zone.register_with_rect(rebind.id, rebind.rect);
                                        if rebind.clicked() {
                                            commands.push(CouchCommand::BeginPttRemap {
                                                gamepad: is_gamepad,
                                            });
                                        }
                                    }
                                },
                            );
                        },
                    );
                });
        }
    });
}

fn draw_pak_and_rumble(
    ui: &mut Ui,
    studio: &ControllerStudioState<'_>,
    snapshot: &GameSnapshot<'_>,
    commands: &mut Vec<CouchCommand>,
    zone: &mut FocusZone,
) {
    let default_acc = AccessoriesState::default();
    let accessories = snapshot.accessories.as_ref().unwrap_or(&default_acc);
    let locked = accessories.p1_locked_reason.is_some();

    if let Some(choice) = form_segmented(
        ui,
        "ctrl-p1-pak",
        accessories.saved_p1,
        &[
            (
                P1AccessoryChoice::RumblePak,
                P1AccessoryChoice::RumblePak.label(),
            ),
            (
                P1AccessoryChoice::ControllerPak,
                P1AccessoryChoice::ControllerPak.label(),
            ),
            (P1AccessoryChoice::None, P1AccessoryChoice::None.label()),
        ],
        FormSegmentedOptions::full_width()
            .with_height(30.0)
            .with_enabled(!locked)
            .with_disabled_reason(accessories.p1_locked_reason),
        Some(zone),
    ) {
        commands.push(CouchCommand::SetP1Accessory(choice));
    }

    if let Some(reason) = accessories.p1_locked_reason {
        ui.add_space(4.0);
        ui.label(
            RichText::new(reason)
                .font(ui_regular(11.5))
                .color(TEXT_SECONDARY),
        );
    } else if accessories.p1_restart_required {
        ui.add_space(6.0);
        let banner_fill =
            Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 20);
        egui::Frame::new()
            .fill(banner_fill)
            .stroke(Stroke::new(1.0, BUILDING))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Active: {}. Restart required to switch to {}.",
                            accessories.active_p1.label(),
                            accessories.saved_p1.label()
                        ))
                        .font(ui_regular(11.5))
                        .color(BUILDING),
                    );
                    let restart_resp = form_compact_button(ui, "Restart Now", 28.0, false);
                    zone.register_with_rect(restart_resp.id, restart_resp.rect);
                    if restart_resp.clicked() {
                        commands.push(CouchCommand::RestartForAccessory);
                    }
                });
            });
    }

    // Deduplicated Host Haptics card: toggle row + inline Test Rumble footer
    // without repeating the haptics status line twice.
    ui.add_space(8.0);
    let active_port = studio.active_port();
    let selected_idx = usize::from(active_port.saturating_sub(1)).min(3);
    let active_pad = accessories.ports[selected_idx];
    let motor_text = if active_pad.guest_motor_active {
        "Motor active"
    } else {
        "Motor idle"
    };
    let haptics_sub = if studio.rumble_enabled {
        format!(
            "Port {active_port} / {} / {motor_text}",
            active_pad.host_haptics.label()
        )
    } else {
        format!("Port {active_port} / Host haptics muted")
    };
    let can_test = studio.rumble_enabled
        && active_pad.host_haptics.can_test()
        && !active_pad.test_rumble_active;

    egui::Frame::new()
        .fill(RAIL_CARD_BG)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            if let Some(next) = form_toggle_row(
                ui,
                "ctrl-host-haptics",
                "Host Haptics",
                studio.rumble_enabled,
                FormToggleOptions::default()
                    .with_subtitle(Some(&haptics_sub))
                    .with_fill(Some(SURFACE)),
                Some(zone),
            ) {
                commands.push(CouchCommand::SetRumbleEnabled(next));
            }
            let r = ui.available_rect_before_wrap();
            hline(ui, r, ui.cursor().top());
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let test_label = if active_pad.test_rumble_active {
                    "Testing..."
                } else {
                    "Test Rumble"
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let test_resp = ui
                        .add_enabled_ui(can_test, |ui| {
                            form_compact_button(ui, test_label, 30.0, false)
                        })
                        .inner;
                    zone.register_enabled_with_rect(test_resp.id, can_test, test_resp.rect);
                    if test_resp.clicked() {
                        commands.push(CouchCommand::TestPortRumble { port: active_port });
                    }
                });
            });
        });

    if snapshot.accessories.is_some() {
        ui.add_space(8.0);
        let _ = form_disclosure(
            ui,
            "fn64-ctrl-pak-backups",
            "Controller Pak Backups",
            None,
            false,
            Some(zone),
            |ui, inner_zone| {
                let mut z = inner_zone;
                ui.spacing_mut().item_spacing.y = 6.0;
                let refresh_resp = ui
                    .add_enabled_ui(!accessories.pak_restore_busy, |ui| {
                        form_compact_button(ui, "Refresh", 28.0, false)
                    })
                    .inner;
                if let Some(zr) = z.as_deref_mut() {
                    zr.register_enabled_with_rect(
                        refresh_resp.id,
                        !accessories.pak_restore_busy,
                        refresh_resp.rect,
                    );
                }
                if refresh_resp.clicked() {
                    commands.push(CouchCommand::RefreshPakBackups);
                }
                if accessories.pak_backups.is_empty() {
                    ui.label(
                        RichText::new("No Controller Pak recovery copies found for this game yet.")
                            .font(ui_regular(11.5))
                            .color(TEXT_MUTED),
                    );
                } else {
                    for item in accessories.pak_backups {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{} ({} KiB)", item.label, item.size_kib))
                                        .font(ui_regular(12.0))
                                        .color(TEXT_SECONDARY),
                                )
                                .truncate(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let restore_enabled = !accessories.pak_restore_busy && !locked;
                                    let restore_resp = ui
                                        .add_enabled_ui(restore_enabled, |ui| {
                                            form_compact_button(ui, "Restore", 28.0, false)
                                        })
                                        .inner;
                                    if let Some(zr) = z.as_deref_mut() {
                                        zr.register_enabled_with_rect(
                                            restore_resp.id,
                                            restore_enabled,
                                            restore_resp.rect,
                                        );
                                    }
                                    if restore_resp.clicked() {
                                        commands.push(CouchCommand::RestorePakBackup {
                                            file_name: item.file_name.to_owned(),
                                        });
                                    }
                                },
                            );
                        });
                    }
                }
                if let Some(status) = accessories.pak_status {
                    ui.label(
                        RichText::new(status)
                            .font(ui_regular(11.5))
                            .color(TEXT_MUTED),
                    );
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::couch::focus::FocusDirection;
    use crate::couch::model::{ControlsState, PakBackupItem};
    use crate::couch::theme::apply_couch_theme;

    fn sample_bindings() -> [(N64Button, &'static str); 14] {
        [
            (N64Button::A, "A"),
            (N64Button::B, "B"),
            (N64Button::Start, "Start"),
            (N64Button::Z, "Z"),
            (N64Button::L, "L"),
            (N64Button::R, "R"),
            (N64Button::CUp, "C-Up"),
            (N64Button::CDown, "C-Down"),
            (N64Button::CLeft, "C-Left"),
            (N64Button::CRight, "C-Right"),
            (N64Button::DUp, "D-Up"),
            (N64Button::DDown, "D-Down"),
            (N64Button::DLeft, "D-Left"),
            (N64Button::DRight, "D-Right"),
        ]
    }

    fn sample_snapshot<'a>(
        bindings: &'a [(N64Button, &'a str)],
        backups: &'a [PakBackupItem<'a>],
        listening: Option<RemapListeningState>,
        glyph_set: InputGlyphSet,
    ) -> GameSnapshot<'a> {
        let (family, device_name, preset) = match glyph_set {
            InputGlyphSet::ClassicSixButton => (
                ControllerFamily::ClassicSixButton,
                "Classic 6-Button Controller",
                ControllerPreset::ClassicSixButton,
            ),
            InputGlyphSet::ShapeButtons => (
                ControllerFamily::ShapeButtons,
                "Shape-Button Gamepad",
                ControllerPreset::ModernDualStick,
            ),
            InputGlyphSet::StandardAbxy => (
                ControllerFamily::StandardAbxy,
                "Standard Gamepad",
                ControllerPreset::ClassicSixButton,
            ),
            InputGlyphSet::KeyboardMouse => (
                ControllerFamily::Unknown,
                "Keyboard",
                ControllerPreset::Keyboard,
            ),
        };
        GameSnapshot {
            controls: Some(ControlsState {
                per_game_profile: false,
                can_use_per_game: true,
                ..ControlsState::default()
            }),
            accessories: Some(AccessoriesState {
                ports: [
                    PortAccessoryStatus {
                        port: 1,
                        device_name: Some(device_name),
                        gamepad_connected: family != ControllerFamily::Unknown,
                        guest_connected: true,
                        guest_motor_active: false,
                        host_haptics: PortHapticCapability::Supported,
                        test_rumble_active: false,
                    },
                    PortAccessoryStatus {
                        port: 2,
                        ..Default::default()
                    },
                    PortAccessoryStatus {
                        port: 3,
                        ..Default::default()
                    },
                    PortAccessoryStatus {
                        port: 4,
                        ..Default::default()
                    },
                ],
                active_p1: P1AccessoryChoice::RumblePak,
                saved_p1: P1AccessoryChoice::RumblePak,
                p1_restart_required: false,
                p1_locked_reason: None,
                pak_backups: backups,
                pak_status: None,
                pak_restore_busy: false,
            }),
            controller_studio: Some(ControllerStudioState {
                selected_port: 1,
                pad_preview: LivePadPreview {
                    device_name,
                    family,
                    connected: family != ControllerFamily::Unknown,
                    preset,
                    raw_stick_x: 0.65,
                    raw_stick_y: 0.72,
                    n64_stick_x: 54,
                    n64_stick_y: 62,
                    buttons_mask: N64Button::A.bit(),
                },
                active_preset: preset,
                deadzone_percent: 12,
                calibration: StickCalibrationUiState::Idle,
                has_custom_calibration: true,
                remap_listening: listening,
                bindings,
                rumble_enabled: true,
                ptt_key_label: "V",
                ptt_gamepad_label: "Off",
                ptt_listening_keyboard: false,
                ptt_listening_gamepad: false,
                glyph_set,
            }),
            glyph_set,
            ..GameSnapshot::default()
        }
    }

    fn collect_text(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        fn walk(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn find_text_center(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<Pos2> {
        fn walk(shape: &egui::epaint::Shape, needle: &str) -> Option<Pos2> {
            match shape {
                egui::epaint::Shape::Text(t) => {
                    if t.galley.text().trim() == needle {
                        let rect = Rect::from_min_size(t.pos, t.galley.size());
                        Some(rect.center())
                    } else {
                        None
                    }
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| walk(&c.shape, needle))
    }

    fn click_pos_and_collect(
        ctx: &egui::Context,
        pos: Pos2,
        snapshot: &GameSnapshot<'_>,
    ) -> Vec<CouchCommand> {
        let mut cmds = Vec::new();
        let make_input = |pressed: bool| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 1200.0))),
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
        };
        let mut out = ctx.run_ui(make_input(true), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_inner(
                    ui,
                    snapshot,
                    &mut cmds,
                    &mut FocusZone::new(FocusZoneId::CONTROLLERS),
                );
            });
        });
        out.textures_delta.clear();
        let mut out = ctx.run_ui(make_input(false), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_inner(
                    ui,
                    snapshot,
                    &mut cmds,
                    &mut FocusZone::new(FocusZoneId::CONTROLLERS),
                );
            });
        });
        out.textures_delta.clear();
        cmds
    }

    fn layout_pass(
        ctx: &egui::Context,
        snapshot: &GameSnapshot<'_>,
    ) -> (Vec<egui::epaint::ClippedShape>, FocusGraph) {
        let mut cmds = Vec::new();
        let mut graph = FocusGraph::new();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 1200.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_with_focus(ui, snapshot, &mut cmds, &mut graph);
            });
        });
        out.textures_delta.clear();
        (out.shapes, graph)
    }

    #[test]
    fn narrow_studio_keeps_calibration_and_binding_labels_readable() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let bindings = [
            (N64Button::CUp, "R-Stick Up"),
            (N64Button::CDown, "R-Stick Down"),
        ];
        let snapshot = sample_snapshot(&bindings, &[], None, InputGlyphSet::StandardAbxy);
        for width in [298.0, 270.0] {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 1600.0))),
                ..Default::default()
            };
            raw.viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(1.5);
            let mut out = ctx.run_ui(raw, |ui| {
                ui.set_width(width);
                draw_inner(
                    ui,
                    &snapshot,
                    &mut Vec::new(),
                    &mut FocusZone::new(FocusZoneId::CONTROLLERS),
                );
            });
            out.textures_delta.clear();
            for label in ["Calibrated", "RS Up", "RS Down", "Custom Octagon / ±80"] {
                let galley = out
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.text().contains(label) => Some(&t.galley),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing {label} at {width}"));
                assert!(!galley.elided, "{label} at {width}");
            }
            let title = find_text_center(&out.shapes, "Deadzone").unwrap();
            let plus = find_text_center(&out.shapes, "+").unwrap();
            assert!((title.y - plus.y).abs() < 1.5, "{title:?} vs {plus:?}");
        }
    }

    #[test]
    fn draw_registers_focus_zone_and_stays_trademark_free() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let bindings = sample_bindings();
        let backups = [PakBackupItem {
            file_name: "before-last-save.mpk",
            label: "Before last save",
            size_kib: 32,
        }];
        let snapshot = sample_snapshot(&bindings, &backups, None, InputGlyphSet::StandardAbxy);

        let (shapes, mut graph) = layout_pass(&ctx, &snapshot);
        let texts = collect_text(&shapes);
        assert!(texts.iter().any(|t| t.contains("Classic 6-Btn")));
        assert!(texts.iter().any(|t| t.contains("Dual-Stick")));
        assert!(texts.iter().any(|t| t.contains("X:+054  Y:+062")));
        assert!(texts.iter().any(|t| t.contains("Host Haptics")));

        // Verify all preset & device labels remain strictly neutral.
        for expected in [
            "Classic 6-Btn",
            "Dual-Stick",
            "Keyboard",
            "Rumble Pak",
            "Controller Pak",
            "Host Haptics",
        ] {
            assert!(
                texts.iter().any(|t| t.contains(expected)),
                "expected neutral label {expected:?} in {texts:?}"
            );
        }

        // Verify FocusZoneId::CONTROLLERS registered real rendered interactive widget IDs
        // (including deadzone stepper buttons, haptics toggle, and disclosure headers)
        // and traverses cleanly with zero dead ends.
        assert_eq!(graph.zones().len(), 1);
        assert_eq!(graph.zones()[0].id(), FocusZoneId::CONTROLLERS);
        assert!(graph.zones()[0].len() >= 20);
        let registered: Vec<_> = graph.zones()[0].controls().to_vec();
        for ctrl in &registered {
            let resp = ctx.read_response(ctrl.id).unwrap_or_else(|| {
                panic!(
                    "FocusZone control {:?} does not match any rendered egui widget",
                    ctrl.id
                )
            });
            assert!(
                resp.rect.is_positive(),
                "FocusZone control {:?} has non-positive rect {:?}",
                ctrl.id,
                resp.rect
            );
            if ctrl.enabled {
                assert!(
                    resp.sense.interactive(),
                    "enabled FocusZone control {:?} is not interactive (sense={:?})",
                    ctrl.id,
                    resp.sense
                );
            }
        }
        // Confirm clicking the exact FocusZone-registered rects for the deadzone '+'
        // stepper and Host Haptics toggle emits their commands (using an isolated
        // egui::Context per click so opening a collapsing disclosure never shifts
        // subsequent widget positions).
        let mut saw_deadzone_inc = false;
        let mut saw_rumble_toggle = false;
        for ctrl in &registered {
            if !ctrl.enabled {
                continue;
            }
            let center = ctx.read_response(ctrl.id).unwrap().rect.center();
            let probe_ctx = egui::Context::default();
            apply_couch_theme(&probe_ctx);
            let _ = layout_pass(&probe_ctx, &snapshot);
            let cmds = click_pos_and_collect(&probe_ctx, center, &snapshot);
            if cmds.contains(&CouchCommand::SetStickDeadzonePercent(13)) {
                saw_deadzone_inc = true;
            }
            if cmds.contains(&CouchCommand::SetRumbleEnabled(false)) {
                saw_rumble_toggle = true;
            }
        }
        assert!(
            saw_deadzone_inc,
            "expected deadzone '+' FocusZone control ID to resolve to the clickable '+' button"
        );
        assert!(
            saw_rumble_toggle,
            "expected Host Haptics FocusZone control ID to resolve to the clickable toggle switch"
        );

        let first = graph.ensure_valid_focus().expect("must focus first control");
        let second = graph
            .navigate(FocusDirection::Down)
            .expect("must advance focus");
        assert_ne!(first, second);

        // Fallback path when controller_studio is None still renders cleanly.
        let fallback_snap = GameSnapshot::default();
        let mut fallback_cmds = Vec::new();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_inner(
                    ui,
                    &fallback_snap,
                    &mut fallback_cmds,
                    &mut FocusZone::new(FocusZoneId::CONTROLLERS),
                );
            });
        });
        out.textures_delta.clear();
        assert!(!out.shapes.is_empty());
    }

    #[test]
    fn controller_panel_emits_preset_deadzone_rumble_pak_and_remap_commands() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let bindings = sample_bindings();
        let snapshot = sample_snapshot(&bindings, &[], None, InputGlyphSet::StandardAbxy);
        let (shapes, _) = layout_pass(&ctx, &snapshot);

        // 1. SelectControllerPreset(ModernDualStick)
        let modern_pos = find_text_center(&shapes, "Dual-Stick").expect("Modern preset btn");
        let cmds = click_pos_and_collect(&ctx, modern_pos, &snapshot);
        assert!(
            cmds.contains(&CouchCommand::SelectControllerPreset(
                ControllerPreset::ModernDualStick
            )),
            "expected SelectControllerPreset(ModernDualStick), got {cmds:?}"
        );

        // 2. SetStickDeadzonePercent (clicking "+" increments 12% -> 13%)
        let plus_pos = find_text_center(&shapes, "+").expect("deadzone + button");
        let cmds = click_pos_and_collect(&ctx, plus_pos, &snapshot);
        assert!(
            cmds.contains(&CouchCommand::SetStickDeadzonePercent(13)),
            "expected SetStickDeadzonePercent(13), got {cmds:?}"
        );

        // 3. BeginStickCalibration & ResetStickCalibration
        let cal_pos = find_text_center(&shapes, "Calibrate Stick...").expect("calibrate button");
        let cmds = click_pos_and_collect(&ctx, cal_pos, &snapshot);
        assert!(cmds.contains(&CouchCommand::BeginStickCalibration));

        let reset_pos = find_text_center(&shapes, "Reset").expect("reset button");
        let cmds = click_pos_and_collect(&ctx, reset_pos, &snapshot);
        assert!(cmds.contains(&CouchCommand::ResetStickCalibration));

        // 4. SetP1Accessory(ControllerPak)
        let pak_pos = find_text_center(&shapes, "Controller Pak").expect("Controller Pak btn");
        let cmds = click_pos_and_collect(&ctx, pak_pos, &snapshot);
        assert!(
            cmds.contains(&CouchCommand::SetP1Accessory(
                P1AccessoryChoice::ControllerPak
            )),
            "expected SetP1Accessory(ControllerPak), got {cmds:?}"
        );

        // 5. TestPortRumble { port: 1 }
        let test_pos = find_text_center(&shapes, "Test Rumble").expect("Test Rumble btn");
        let cmds = click_pos_and_collect(&ctx, test_pos, &snapshot);
        assert!(
            cmds.contains(&CouchCommand::TestPortRumble { port: 1 }),
            "expected TestPortRumble(1), got {cmds:?}"
        );

        // 6. SetRumbleEnabled(false) by clicking the toggle switch aligned with "Host Haptics"
        let haptics_pos = find_text_center(&shapes, "Host Haptics").expect("Host Haptics row");
        let toggle_pos = Pos2::new(365.0, haptics_pos.y + 6.0);
        let cmds = click_pos_and_collect(&ctx, toggle_pos, &snapshot);
        assert!(
            cmds.contains(&CouchCommand::SetRumbleEnabled(false)),
            "expected SetRumbleEnabled(false), got {cmds:?}"
        );

        // 7. BeginButtonRemap(N64Button::Z)
        let z_pos = find_text_center(&shapes, "Z").expect("Z remap row");
        let cmds = click_pos_and_collect(&ctx, z_pos, &snapshot);
        assert!(
            cmds.contains(&CouchCommand::BeginButtonRemap(N64Button::Z)),
            "expected BeginButtonRemap(Z), got {cmds:?}"
        );

        // 8. CancelButtonRemap via clicking Cancel in listening state
        let listening_snap = sample_snapshot(
            &bindings,
            &[],
            Some(RemapListeningState {
                button: N64Button::Z,
                remaining_secs: 4,
            }),
            InputGlyphSet::ClassicSixButton,
        );
        let (listening_shapes, _) = layout_pass(&ctx, &listening_snap);
        let listening_texts = collect_text(&listening_shapes);
        assert!(
            listening_texts
                .iter()
                .any(|t| t.contains("Press any button... (4s)")),
            "expected amber listening prompt in {listening_texts:?}"
        );
        let cancel_pos = find_text_center(&listening_shapes, "Cancel").expect("Cancel button");
        let cmds = click_pos_and_collect(&ctx, cancel_pos, &listening_snap);
        assert!(
            cmds.contains(&CouchCommand::CancelButtonRemap),
            "expected CancelButtonRemap, got {cmds:?}"
        );
    }

    #[test]
    fn footer_glyphs_stay_single_device_pure_for_keyboard_and_gamepad() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let footer_text = |glyph_set| {
            let snapshot = GameSnapshot {
                glyph_set,
                ..Default::default()
            };
            let mut output = ctx.run_ui(Default::default(), |ui| draw_footer(ui, &snapshot));
            output.textures_delta.clear();
            collect_text(&output.shapes)
        };
        let kb_texts = footer_text(InputGlyphSet::KeyboardMouse);
        assert!(kb_texts.iter().any(|t| t == "Arrows"));
        assert!(kb_texts.iter().any(|t| t == "Esc"));
        assert!(!kb_texts.iter().any(|t| t == "D-Pad"));

        let pad_texts = footer_text(InputGlyphSet::ShapeButtons);
        assert_eq!(
            InputGlyphSet::ShapeButtons.cap_label(UiAction::Navigate),
            "D-Pad"
        );
        assert_eq!(
            InputGlyphSet::ShapeButtons.cap_label(UiAction::Select),
            "Cross"
        );
        assert_eq!(
            InputGlyphSet::ShapeButtons.cap_label(UiAction::Back),
            "Circle"
        );
        assert!(pad_texts.iter().any(|t| t == "Navigate"));
        assert!(pad_texts.iter().any(|t| t == "Rebind"));
        assert!(pad_texts.iter().any(|t| t == "Back"));
        assert!(!pad_texts.iter().any(|t| t == "Esc"));
        assert!(!pad_texts.iter().any(|t| t == "Arrows"));
        assert!(!pad_texts.iter().any(|t| t == "Enter"));
    }

    #[test]
    fn remap_grid_preserves_pairing_while_listening_and_deadzone_stepper_is_32pt() {
        fn unclipped_text_rect(
            shapes: &[egui::epaint::ClippedShape],
            needle: &str,
        ) -> Option<Rect> {
            fn walk(shape: &egui::epaint::Shape, needle: &str) -> Option<Rect> {
                match shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == needle => {
                        Some(t.visual_bounding_rect())
                    }
                    egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|c| walk(&c.shape, needle))
        }

        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let bindings = sample_bindings();
        let idle_snap = sample_snapshot(&bindings, &[], None, InputGlyphSet::ClassicSixButton);
        let (idle_shapes, _) = layout_pass(&ctx, &idle_snap);

        // Deadzone +/- buttons must be at least 32x32 and 12% value label unclipped.
        let minus_rect = unclipped_text_rect(&idle_shapes, "-").expect("deadzone -");
        let plus_rect = unclipped_text_rect(&idle_shapes, "+").expect("deadzone +");
        let pct_rect = unclipped_text_rect(&idle_shapes, "12%").expect("deadzone 12%");
        let stepper_btn_rect = |center: Pos2| {
            idle_shapes.iter().find_map(|c| match &c.shape {
                egui::epaint::Shape::Rect(r)
                    if r.rect.contains(center) && r.rect.width() <= 40.0 && r.rect.height() >= 30.0 =>
                {
                    Some(r.rect)
                }
                _ => None,
            })
        };
        let minus_box = stepper_btn_rect(minus_rect.center()).expect("deadzone - button box");
        let plus_box = stepper_btn_rect(plus_rect.center()).expect("deadzone + button box");
        assert!(
            minus_box.width() >= 31.5 && minus_box.height() >= 31.5,
            "deadzone - button must be 32x32, got {minus_box:?}"
        );
        assert!(
            plus_box.width() >= 31.5 && plus_box.height() >= 31.5,
            "deadzone + button must be 32x32, got {plus_box:?}"
        );
        assert!(
            pct_rect.left() >= minus_box.right() && pct_rect.right() <= plus_box.left(),
            "deadzone value ({pct_rect:?}) must sit cleanly between - ({minus_box:?}) and + ({plus_box:?})"
        );

        let idle_z = unclipped_text_rect(&idle_shapes, "Z").expect("idle Z");
        let idle_start = unclipped_text_rect(&idle_shapes, "Start").expect("idle Start");
        let idle_l = unclipped_text_rect(&idle_shapes, "L").expect("idle L");
        let idle_r = unclipped_text_rect(&idle_shapes, "R").expect("idle R");
        assert!(
            (idle_z.center().y - idle_start.center().y).abs() < 2.0,
            "idle Z and Start must share a row"
        );
        assert!(
            (idle_l.center().y - idle_r.center().y).abs() < 2.0,
            "idle L and R must share a row"
        );

        // Entering listening state on Z must keep Z/Start paired on the same row and L/R paired
        // identically without reflowing columns, placing the listening prompt + Cancel cleanly below Z/Start.
        let listening_snap = sample_snapshot(
            &bindings,
            &[],
            Some(RemapListeningState {
                button: N64Button::Z,
                remaining_secs: 4,
            }),
            InputGlyphSet::ClassicSixButton,
        );
        let (listening_shapes, _) = layout_pass(&ctx, &listening_snap);
        let list_z = unclipped_text_rect(&listening_shapes, "Z").expect("listening Z");
        let list_start = unclipped_text_rect(&listening_shapes, "Start").expect("listening Start");
        let list_l = unclipped_text_rect(&listening_shapes, "L").expect("listening L");
        let list_r = unclipped_text_rect(&listening_shapes, "R").expect("listening R");
        let cancel_rect =
            unclipped_text_rect(&listening_shapes, "Cancel").expect("listening Cancel");

        assert!(
            (list_z.center().y - list_start.center().y).abs() < 2.0,
            "listening on Z must keep Z ({list_z:?}) and Start ({list_start:?}) on the same row"
        );
        assert!(
            (list_z.left() - idle_z.left()).abs() < 2.0
                && (list_start.left() - idle_start.left()).abs() < 2.0
                && (list_l.left() - idle_l.left()).abs() < 2.0
                && (list_r.left() - idle_r.left()).abs() < 2.0,
            "listening must not reflow remap grid columns"
        );
        assert!(
            (list_l.center().y - list_r.center().y).abs() < 2.0,
            "L ({list_l:?}) and R ({list_r:?}) must stay paired on the same row"
        );
        assert!(
            cancel_rect.top() > list_z.bottom() && cancel_rect.bottom() < list_l.top(),
            "listening prompt + Cancel ({cancel_rect:?}) must appear cleanly between Z/Start ({list_z:?}) and L/R ({list_l:?})"
        );
    }

    #[test]
    fn nso_n64_controller_panel_hides_dual_stick_and_shows_original_n64() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let bindings = sample_bindings();
        let mut snapshot = sample_snapshot(&bindings, &[], None, InputGlyphSet::ClassicSixButton);
        // Even if the stored preset is ModernDualStick, NSO N64 hides Dual-Stick
        // and surfaces Original N64 + Keyboard cleanly.
        snapshot.controller_studio.as_mut().unwrap().active_preset =
            ControllerPreset::ModernDualStick;

        let (shapes, _) = layout_pass(&ctx, &snapshot);
        let texts = collect_text(&shapes);
        assert!(
            texts.iter().any(|t| t == "Original N64"),
            "NSO N64 controller panel must show Original N64; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Keyboard"),
            "NSO N64 controller panel must keep Keyboard reachable; got {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == "Dual-Stick" || t == "Classic 6-Btn"),
            "NSO N64 controller panel must hide Dual-Stick/Classic 6-Btn; got {texts:?}"
        );

        let orig_pos = find_text_center(&shapes, "Original N64").expect("Original N64 button");
        let orig_cmds = click_pos_and_collect(&ctx, orig_pos, &snapshot);
        assert!(
            orig_cmds.contains(&CouchCommand::SelectControllerPreset(
                ControllerPreset::ClassicSixButton
            )),
            "clicking Original N64 when ModernDualStick was stored must emit SelectControllerPreset(ClassicSixButton); got {orig_cmds:?}"
        );

        let kb_pos = find_text_center(&shapes, "Keyboard").expect("Keyboard button");
        let cmds = click_pos_and_collect(&ctx, kb_pos, &snapshot);
        assert!(
            cmds.contains(&CouchCommand::SelectControllerPreset(
                ControllerPreset::Keyboard
            )),
            "expected SelectControllerPreset(Keyboard), got {cmds:?}"
        );
    }
}

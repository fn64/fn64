//! Presentation-only live N64 Controller Input Visualizer overlay.
//!
//! Draws a non-interactive schematic of an N64 controller (L/R bumpers, Z
//! trigger, D-pad, octagonal-gate analog stick with live deflection vector and
//! coordinate readout, Start, A/B face buttons, and the 4-button C-cluster)
//! using `fn64-ui`'s existing N64 hardware accent palette.
//!
//! Strictly presentation-only: reads an immutable [`InputVisualizerSnapshot`]
//! and never mutates guest RDRAM, input state, or emulation timing.

use crate::model::{InputVisualizerPosition, InputVisualizerSnapshot, N64Button};
use crate::overlay::{A_BLUE, B_GREEN, C_YELLOW, INK, MUTED, START_RED};
use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Shape, Stroke, Vec2};

/// Reference N64 full-scale analog stick deflection (`OSContPad.stick_x/y`).
pub const N64_STICK_VISUAL_SCALE: f32 = 80.0;

/// Normalized 45-degree diagonal notch coordinate on the N64 octagonal gate
/// (`68 / 80 = 0.85`). Shared with `fn64-shell`'s gamepad octagonal mapper so
/// visual geometry and stick projection keep one source of truth.
pub const N64_OCTAGON_DIAGONAL_RATIO: f32 = 0.85;

const PANEL_WIDTH: f32 = 264.0;
const PANEL_HEIGHT: f32 = 122.0;
const MARGIN: f32 = 12.0;
const FRAME_PAD_X: f32 = 20.0;
const FRAME_HEADER_AND_PAD_Y: f32 = 38.0;

const IDLE_FILL: Color32 = Color32::from_rgb(0x22, 0x22, 0x28);
const IDLE_STROKE: Color32 = Color32::from_rgb(0x45, 0x45, 0x50);
const GATE_FILL: Color32 = Color32::from_rgb(0x18, 0x18, 0x1E);
const GATE_CROSSHAIR: Color32 = Color32::from_rgb(0x2E, 0x2E, 0x36);

/// Draw the live N64 controller input visualizer anchored inside `ctx.content_rect()`.
pub(crate) fn draw_input_visualizer(ctx: &egui::Context, snapshot: &InputVisualizerSnapshot) {
    let screen = ctx.content_rect();
    let margin = MARGIN
        .min((screen.width() * 0.05).max(4.0))
        .min((screen.height() * 0.05).max(4.0));
    let avail_w = (screen.width() - margin * 2.0 - FRAME_PAD_X).max(48.0);
    let avail_h = (screen.height() - margin * 2.0 - FRAME_HEADER_AND_PAD_Y).max(32.0);
    let scale = (avail_w / PANEL_WIDTH).min(avail_h / PANEL_HEIGHT).min(1.0);
    let inner_pad_x = (10.0 * scale).round().clamp(4.0, 10.0) as i8;
    let inner_pad_y = (8.0 * scale).round().clamp(3.0, 8.0) as i8;
    let header_font = (13.0 * scale).clamp(9.0, 13.0);

    let (anchor, offset) = match snapshot.position {
        InputVisualizerPosition::BottomLeft => (Align2::LEFT_BOTTOM, Vec2::new(margin, -margin)),
        InputVisualizerPosition::BottomRight => (Align2::RIGHT_BOTTOM, Vec2::new(-margin, -margin)),
        InputVisualizerPosition::TopRight => (Align2::RIGHT_TOP, Vec2::new(-margin, margin)),
    };
    let frame = egui::Frame::new()
        .fill(Color32::from_black_alpha(205))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(inner_pad_x, inner_pad_y))
        .stroke(Stroke::new(1.0, Color32::from_rgb(0x2A, 0x2A, 0x2F)));

    egui::Area::new(egui::Id::new("fn64-input-visualizer"))
        .order(egui::Order::Foreground)
        .anchor(anchor, offset)
        .movable(false)
        .interactable(false)
        .show(ctx, |ui| {
            frame.show(ui, |ui| {
                let state = snapshot.state;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("P{}", state.port))
                            .color(INK)
                            .size(header_font)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(format!("X:{:+04} Y:{:+04}", state.stick_x, state.stick_y))
                            .color(MUTED)
                            .monospace()
                            .size(header_font),
                    );
                    if state.rumble_active {
                        ui.label(
                            RichText::new("RUMBLE")
                                .color(START_RED)
                                .size(header_font)
                                .strong(),
                        );
                    }
                });
                ui.add_space(4.0 * scale);
                let (response, painter) = ui.allocate_painter(
                    Vec2::new(PANEL_WIDTH * scale, PANEL_HEIGHT * scale),
                    egui::Sense::hover(),
                );
                paint_controller(&painter, response.rect, scale, state);
            });
        });
}

fn paint_controller(
    painter: &egui::Painter,
    rect: Rect,
    scale: f32,
    state: crate::model::ControllerVisualizerState,
) {
    let ox = rect.min.x;
    let oy = rect.min.y;
    let pt = |x: f32, y: f32| Pos2::new(ox + x * scale, oy + y * scale);
    let sz = |w: f32, h: f32| Vec2::new(w * scale, h * scale);
    let label_size = (11.5 * scale).clamp(7.5, 11.5);

    // L / R shoulder bumpers.
    paint_pill_button(
        painter,
        Rect::from_min_size(pt(6.0, 2.0), sz(56.0, 18.0)),
        "L",
        label_size,
        state.is_pressed(N64Button::L),
        INK,
    );
    paint_pill_button(
        painter,
        Rect::from_min_size(pt(PANEL_WIDTH - 62.0, 2.0), sz(56.0, 18.0)),
        "R",
        label_size,
        state.is_pressed(N64Button::R),
        INK,
    );

    // D-Pad (left cluster).
    paint_dpad(painter, pt(38.0, 62.0), scale, state);

    // Analog stick inside an authentic octagonal gate (center-left).
    paint_octagonal_stick(painter, pt(112.0, 62.0), 28.0 * scale, scale, state);

    // Z trigger below the center prong.
    paint_pill_button(
        painter,
        Rect::from_min_size(pt(88.0, 99.0), sz(48.0, 18.0)),
        "Z",
        label_size,
        state.is_pressed(N64Button::Z),
        INK,
    );

    // Start button (center).
    paint_round_button(
        painter,
        pt(158.0, 46.0),
        10.0 * scale,
        "S",
        label_size,
        state.is_pressed(N64Button::Start),
        START_RED,
    );

    // B (green) and A (blue) staggered face buttons.
    paint_round_button(
        painter,
        pt(186.0, 72.0),
        12.5 * scale,
        "B",
        label_size,
        state.is_pressed(N64Button::B),
        B_GREEN,
    );
    paint_round_button(
        painter,
        pt(206.0, 94.0),
        12.5 * scale,
        "A",
        label_size,
        state.is_pressed(N64Button::A),
        A_BLUE,
    );

    // C-Cluster diamond (yellow directional buttons).
    let c_center = pt(228.0, 48.0);
    let c_offset = 17.0 * scale;
    let c_radius = 8.5 * scale;
    paint_c_button(
        painter,
        c_center + Vec2::new(0.0, -c_offset),
        c_radius,
        Vec2::new(0.0, -1.0),
        state.is_pressed(N64Button::CUp),
    );
    paint_c_button(
        painter,
        c_center + Vec2::new(0.0, c_offset),
        c_radius,
        Vec2::new(0.0, 1.0),
        state.is_pressed(N64Button::CDown),
    );
    paint_c_button(
        painter,
        c_center + Vec2::new(-c_offset, 0.0),
        c_radius,
        Vec2::new(-1.0, 0.0),
        state.is_pressed(N64Button::CLeft),
    );
    paint_c_button(
        painter,
        c_center + Vec2::new(c_offset, 0.0),
        c_radius,
        Vec2::new(1.0, 0.0),
        state.is_pressed(N64Button::CRight),
    );
}

fn paint_pill_button(
    painter: &egui::Painter,
    rect: Rect,
    label: &str,
    font_size: f32,
    pressed: bool,
    active_color: Color32,
) {
    let (fill, stroke, text_color) = if pressed {
        (
            active_color,
            Stroke::new(1.5, INK),
            Color32::from_rgb(0x10, 0x10, 0x14),
        )
    } else {
        (IDLE_FILL, Stroke::new(1.0, IDLE_STROKE), MUTED)
    };
    painter.rect(
        rect,
        CornerRadius::same(5),
        fill,
        stroke,
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(font_size),
        text_color,
    );
}

fn paint_round_button(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    label: &str,
    font_size: f32,
    pressed: bool,
    accent: Color32,
) {
    let (fill, stroke, text_color) = if pressed {
        (accent, Stroke::new(1.8, INK), Color32::WHITE)
    } else {
        (
            dim_color(accent, 55),
            Stroke::new(1.2, dim_color(accent, 175)),
            dim_color(INK, 180),
        )
    };
    painter.circle(center, radius, fill, stroke);
    painter.text(
        center,
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(font_size),
        text_color,
    );
}

fn paint_c_button(painter: &egui::Painter, center: Pos2, radius: f32, dir: Vec2, pressed: bool) {
    let (fill, stroke, arrow_color) = if pressed {
        (
            C_YELLOW,
            Stroke::new(1.6, INK),
            Color32::from_rgb(0x14, 0x14, 0x17),
        )
    } else {
        (
            dim_color(C_YELLOW, 48),
            Stroke::new(1.1, dim_color(C_YELLOW, 165)),
            dim_color(C_YELLOW, 200),
        )
    };
    painter.circle(center, radius, fill, stroke);

    // Paint a small directional triangle using raw geometry so we never rely on
    // Unicode arrow glyphs in the bundled font.
    let perp = Vec2::new(-dir.y, dir.x);
    let tip = center + dir * (radius * 0.48);
    let base = center - dir * (radius * 0.34);
    let half_w = radius * 0.42;
    let points = vec![tip, base + perp * half_w, base - perp * half_w];
    painter.add(Shape::convex_polygon(points, arrow_color, Stroke::NONE));
}

fn paint_dpad(
    painter: &egui::Painter,
    center: Pos2,
    scale: f32,
    state: crate::model::ControllerVisualizerState,
) {
    let arm_len = 16.0 * scale;
    let arm_thick = 14.0 * scale;
    let half = arm_thick * 0.5;

    let hub = Rect::from_center_size(center, Vec2::splat(arm_thick));
    painter.rect_filled(hub, CornerRadius::ZERO, IDLE_FILL);

    let arms = [
        (
            N64Button::DUp,
            Rect::from_min_max(
                Pos2::new(center.x - half, center.y - half - arm_len),
                Pos2::new(center.x + half, center.y - half),
            ),
        ),
        (
            N64Button::DDown,
            Rect::from_min_max(
                Pos2::new(center.x - half, center.y + half),
                Pos2::new(center.x + half, center.y + half + arm_len),
            ),
        ),
        (
            N64Button::DLeft,
            Rect::from_min_max(
                Pos2::new(center.x - half - arm_len, center.y - half),
                Pos2::new(center.x - half, center.y + half),
            ),
        ),
        (
            N64Button::DRight,
            Rect::from_min_max(
                Pos2::new(center.x + half, center.y - half),
                Pos2::new(center.x + half + arm_len, center.y + half),
            ),
        ),
    ];

    for (button, arm_rect) in arms {
        let pressed = state.is_pressed(button);
        let fill = if pressed { INK } else { IDLE_FILL };
        let stroke = if pressed {
            Stroke::new(1.2, Color32::WHITE)
        } else {
            Stroke::new(1.0, IDLE_STROKE)
        };
        painter.rect(
            arm_rect,
            CornerRadius::same(2),
            fill,
            stroke,
            egui::StrokeKind::Inside,
        );
    }
    painter.circle_filled(center, 3.0 * scale, Color32::from_rgb(0x32, 0x32, 0x3A));
}

fn paint_octagonal_stick(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    scale: f32,
    state: crate::model::ControllerVisualizerState,
) {
    let d = radius * N64_OCTAGON_DIAGONAL_RATIO;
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
    painter.add(Shape::convex_polygon(
        vertices,
        GATE_FILL,
        Stroke::new(1.2, IDLE_STROKE),
    ));

    // Subtle axis crosshairs.
    let inset = 3.0 * scale;
    painter.line_segment(
        [
            center + Vec2::new(-radius + inset, 0.0),
            center + Vec2::new(radius - inset, 0.0),
        ],
        Stroke::new(1.0, GATE_CROSSHAIR),
    );
    painter.line_segment(
        [
            center + Vec2::new(0.0, -radius + inset),
            center + Vec2::new(0.0, radius - inset),
        ],
        Stroke::new(1.0, GATE_CROSSHAIR),
    );

    // egui y grows downward; N64 stick_y grows upward.
    let (nx, ny) = state.normalized_stick();
    let knob = center + Vec2::new(nx, -ny) * (radius - 4.0 * scale);
    let deflected = state.stick_x != 0 || state.stick_y != 0;
    if deflected {
        painter.line_segment(
            [center, knob],
            Stroke::new((2.0 * scale).max(1.0), dim_color(C_YELLOW, 200)),
        );
    }
    let knob_fill = if deflected { C_YELLOW } else { INK };
    painter.circle(
        knob,
        (5.5 * scale).max(2.5),
        knob_fill,
        Stroke::new(1.2, Color32::from_rgb(0x14, 0x14, 0x17)),
    );
}

fn dim_color(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

//! Custom-painted physical controller glyph badges and N64 target badges.
//!
//! Uses pure `egui::Painter` geometry for PlayStation geometric face icons
//! (Cross, Circle, Square, Triangle) and directional arrows so bundled Latin
//! fonts never render missing-glyph boxes on any platform.

use egui::{
    Align2, Color32, CornerRadius, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, Ui, Vec2,
};

use super::model::{ControllerProfile, PhysicalButton};
use crate::couch::theme::{
    mono_medium, mono_semibold, ui_semibold, ALERT, BUILDING, HAIRLINE_STRONG, RAISED, READY,
    SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
use crate::model::N64Button;
use crate::overlay::{A_BLUE, B_GREEN, C_YELLOW, START_RED};

/// Xbox face-button accent rings (matching Comp B).
const XBOX_A_GREEN: Color32 = Color32::from_rgb(0x34, 0xC7, 0x7B);
const XBOX_B_RED: Color32 = Color32::from_rgb(0xE5, 0x5B, 0x61);
const XBOX_X_BLUE: Color32 = Color32::from_rgb(0x4A, 0x8F, 0xFF);
const XBOX_Y_AMBER: Color32 = Color32::from_rgb(0xF5, 0xB3, 0x01);

/// PlayStation shape accents (matching Comp C).
pub(crate) const PS_CROSS_BLUE: Color32 = Color32::from_rgb(0x63, 0x95, 0xFF);
pub(crate) const PS_CIRCLE_RED: Color32 = Color32::from_rgb(0xF0, 0x6C, 0x6C);
pub(crate) const PS_SQUARE_PINK: Color32 = Color32::from_rgb(0xE8, 0x79, 0xB8);
pub(crate) const PS_TRIANGLE_GREEN: Color32 = Color32::from_rgb(0x3C, 0xD4, 0xA0);

/// Paint the N64 hardware-colored target badge on the left of a binding row
/// (Blue A, Green B, Red S, Yellow C arrows, Slate Z/L/R/D-Pad).
pub fn paint_n64_button_badge(painter: &Painter, center: Pos2, size: f32, button: N64Button) {
    let radius = size * 0.5;
    match button {
        N64Button::A => {
            painter.circle_filled(center, radius, A_BLUE);
            painter.text(center, Align2::CENTER_CENTER, "A", ui_semibold(size * 0.48), Color32::WHITE);
        }
        N64Button::B => {
            painter.circle_filled(center, radius, B_GREEN);
            painter.text(center, Align2::CENTER_CENTER, "B", ui_semibold(size * 0.48), Color32::WHITE);
        }
        N64Button::Start => {
            painter.circle_filled(center, radius, START_RED);
            painter.text(center, Align2::CENTER_CENTER, "S", ui_semibold(size * 0.48), Color32::WHITE);
        }
        N64Button::CUp | N64Button::CDown | N64Button::CLeft | N64Button::CRight => {
            painter.circle_filled(center, radius, C_YELLOW);
            let dir = match button {
                N64Button::CUp => Vec2::new(0.0, -1.0),
                N64Button::CDown => Vec2::new(0.0, 1.0),
                N64Button::CLeft => Vec2::new(-1.0, 0.0),
                N64Button::CRight => Vec2::new(1.0, 0.0),
                _ => Vec2::ZERO,
            };
            paint_direction_triangle(
                painter,
                center,
                radius * 0.46,
                dir,
                Color32::from_rgb(0x14, 0x16, 0x1E),
            );
        }
        N64Button::Z | N64Button::L | N64Button::R => {
            let rect = Rect::from_center_size(center, Vec2::splat(size));
            painter.rect(
                rect,
                CornerRadius::same(7),
                RAISED,
                Stroke::new(1.0, HAIRLINE_STRONG),
                StrokeKind::Inside,
            );
            painter.text(
                center,
                Align2::CENTER_CENTER,
                button.label(),
                mono_semibold(size * 0.44),
                TEXT_SECONDARY,
            );
        }
        N64Button::DUp | N64Button::DDown | N64Button::DLeft | N64Button::DRight => {
            let rect = Rect::from_center_size(center, Vec2::splat(size));
            painter.rect(
                rect,
                CornerRadius::same(7),
                RAISED,
                Stroke::new(1.0, HAIRLINE_STRONG),
                StrokeKind::Inside,
            );
            let dir = match button {
                N64Button::DUp => Vec2::new(0.0, -1.0),
                N64Button::DDown => Vec2::new(0.0, 1.0),
                N64Button::DLeft => Vec2::new(-1.0, 0.0),
                N64Button::DRight => Vec2::new(1.0, 0.0),
                _ => Vec2::ZERO,
            };
            paint_direction_triangle(painter, center, radius * 0.40, dir, TEXT_SECONDARY);
        }
    }
}

/// Paint a slate summary badge (`"LS"` or `"+"`) for the Analog Stick / D-Pad cards.
pub fn paint_slate_summary_badge(painter: &Painter, center: Pos2, size: f32, text: &str) {
    let rect = Rect::from_center_size(center, Vec2::splat(size));
    painter.rect(
        rect,
        CornerRadius::same(7),
        RAISED,
        Stroke::new(1.0, HAIRLINE_STRONG),
        StrokeKind::Inside,
    );
    painter.text(
        center,
        Align2::CENTER_CENTER,
        text,
        mono_semibold(size * 0.40),
        TEXT_SECONDARY,
    );
}

/// Paint a crisp directional arrow triangle inside a badge or diagram.
pub fn paint_direction_triangle(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    dir: Vec2,
    color: Color32,
) {
    let perp = Vec2::new(-dir.y, dir.x);
    let tip = center + dir * radius;
    let base = center - dir * (radius * 0.65);
    let half_w = radius * 0.88;
    painter.add(Shape::convex_polygon(
        vec![tip, base + perp * half_w, base - perp * half_w],
        color,
        Stroke::NONE,
    ));
}

/// Paint a subtle recessed keyboard keycap pill (e.g. `Space`, `LShift`, `Q`).
pub fn paint_keycap_pill(
    painter: &Painter,
    right_center: Pos2,
    label: &str,
    height: f32,
    prominent: bool,
    conflict: bool,
) -> f32 {
    let text_color = if conflict {
        ALERT
    } else if prominent {
        TEXT
    } else {
        TEXT_MUTED
    };
    let font = if prominent {
        mono_semibold(11.5)
    } else {
        mono_medium(10.5)
    };
    let galley = painter.layout_no_wrap(label.to_owned(), font, text_color);
    let width = (galley.size().x + 14.0).max(26.0);
    let rect = Rect::from_min_size(
        Pos2::new(right_center.x - width, right_center.y - height * 0.5),
        Vec2::new(width, height),
    );
    let fill = if conflict {
        Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 28)
    } else if prominent {
        RAISED
    } else {
        SURFACE
    };
    let stroke = if conflict {
        Stroke::new(1.2, ALERT)
    } else if prominent {
        Stroke::new(1.0, HAIRLINE_STRONG)
    } else {
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 22))
    };
    painter.rect(rect, CornerRadius::same(6), fill, stroke, StrokeKind::Inside);
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    painter.galley(pos.min, galley, text_color);
    width
}

/// Paint a physical gamepad button glyph aligned to `right_center`, returning
/// the painted width so callers can place secondary keycaps beside it cleanly.
pub fn paint_physical_button_badge(
    painter: &Painter,
    right_center: Pos2,
    profile: ControllerProfile,
    button: PhysicalButton,
    height: f32,
    conflict: bool,
) -> f32 {
    // 1. PlayStation geometric face shapes (Cross / Circle / Square / Triangle).
    if profile == ControllerProfile::PlayStation
        && matches!(
            button,
            PhysicalButton::South
                | PhysicalButton::East
                | PhysicalButton::West
                | PhysicalButton::North
        )
    {
        let diameter = height.max(24.0);
        let center = Pos2::new(right_center.x - diameter * 0.5, right_center.y);
        let (accent, shape_kind) = match button {
            PhysicalButton::South => (PS_CROSS_BLUE, PsShape::Cross),
            PhysicalButton::East => (PS_CIRCLE_RED, PsShape::Circle),
            PhysicalButton::West => (PS_SQUARE_PINK, PsShape::Square),
            PhysicalButton::North => (PS_TRIANGLE_GREEN, PsShape::Triangle),
            _ => unreachable!(),
        };
        let border = if conflict { ALERT } else { accent };
        let fill = if conflict {
            Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 34)
        } else {
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 26)
        };
        painter.circle(center, diameter * 0.5 - 0.5, fill, Stroke::new(1.3, border));
        paint_ps_shape(painter, center, diameter * 0.24, shape_kind, if conflict { ALERT } else { accent });
        return diameter;
    }

    // 2. Xbox colored circular face buttons (A / B / X / Y).
    if profile == ControllerProfile::Xbox
        && matches!(
            button,
            PhysicalButton::South
                | PhysicalButton::East
                | PhysicalButton::West
                | PhysicalButton::North
        )
    {
        let diameter = height.max(24.0);
        let center = Pos2::new(right_center.x - diameter * 0.5, right_center.y);
        let accent = match button {
            PhysicalButton::South => XBOX_A_GREEN,
            PhysicalButton::East => XBOX_B_RED,
            PhysicalButton::West => XBOX_X_BLUE,
            PhysicalButton::North => XBOX_Y_AMBER,
            _ => TEXT_SECONDARY,
        };
        let border = if conflict { ALERT } else { accent };
        let fill = if conflict {
            Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 34)
        } else {
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 28)
        };
        painter.circle(center, diameter * 0.5 - 0.5, fill, Stroke::new(1.3, border));
        painter.text(
            center,
            Align2::CENTER_CENTER,
            profile.glyph_label(button),
            ui_semibold(12.0),
            if conflict { ALERT } else { accent },
        );
        return diameter;
    }

    // 3. Switch Pro circular face buttons (B / A / Y / X).
    if profile == ControllerProfile::SwitchPro
        && matches!(
            button,
            PhysicalButton::South
                | PhysicalButton::East
                | PhysicalButton::West
                | PhysicalButton::North
        )
    {
        let diameter = height.max(24.0);
        let center = Pos2::new(right_center.x - diameter * 0.5, right_center.y);
        let border = if conflict { ALERT } else { HAIRLINE_STRONG };
        let fill = if conflict {
            Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 34)
        } else {
            RAISED
        };
        painter.circle(center, diameter * 0.5 - 0.5, fill, Stroke::new(1.25, border));
        painter.text(
            center,
            Align2::CENTER_CENTER,
            profile.glyph_label(button),
            ui_semibold(12.0),
            if conflict { ALERT } else { TEXT },
        );
        return diameter;
    }

    // 4. Right-stick directional pills (`RS` + crisp vector arrow).
    if button.is_right_stick() {
        let dir = match button {
            PhysicalButton::RightStickUp => Vec2::new(0.0, -1.0),
            PhysicalButton::RightStickDown => Vec2::new(0.0, 1.0),
            PhysicalButton::RightStickLeft => Vec2::new(-1.0, 0.0),
            PhysicalButton::RightStickRight => Vec2::new(1.0, 0.0),
            _ => Vec2::ZERO,
        };
        let label_galley = painter.layout_no_wrap(
            "RS".to_owned(),
            mono_semibold(11.5),
            if conflict { ALERT } else { TEXT },
        );
        let width = (label_galley.size().x + 28.0).max(48.0);
        let rect = Rect::from_min_size(
            Pos2::new(right_center.x - width, right_center.y - height * 0.5),
            Vec2::new(width, height),
        );
        let fill = if conflict {
            Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 32)
        } else {
            RAISED
        };
        let stroke = if conflict {
            Stroke::new(1.25, ALERT)
        } else {
            Stroke::new(1.0, HAIRLINE_STRONG)
        };
        painter.rect(rect, CornerRadius::same(7), fill, stroke, StrokeKind::Inside);
        painter.galley(
            Pos2::new(rect.left() + 9.0, rect.center().y - label_galley.size().y * 0.5),
            label_galley,
            if conflict { ALERT } else { TEXT },
        );
        paint_direction_triangle(
            painter,
            Pos2::new(rect.right() - 12.0, rect.center().y),
            4.2,
            dir,
            if conflict { ALERT } else { BUILDING },
        );
        return width;
    }

    // 5. Shoulder/trigger/menu/misc pill badge.
    let text = profile.glyph_label(button);
    paint_pill_text(painter, right_center, text, height, conflict)
}

/// Paint a generic pill badge (used for fallback labels like `"L-Stick"`,
/// `"D-Pad"`, `"R-Stick"`, or profile shoulders/triggers).
pub fn paint_pill_text(
    painter: &Painter,
    right_center: Pos2,
    label: &str,
    height: f32,
    conflict: bool,
) -> f32 {
    let text_color = if conflict { ALERT } else { TEXT };
    let galley = painter.layout_no_wrap(label.to_owned(), mono_semibold(11.5), text_color);
    let width = (galley.size().x + 18.0).max(36.0);
    let rect = Rect::from_min_size(
        Pos2::new(right_center.x - width, right_center.y - height * 0.5),
        Vec2::new(width, height),
    );
    let fill = if conflict {
        Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 34)
    } else {
        RAISED
    };
    let stroke = if conflict {
        Stroke::new(1.25, ALERT)
    } else {
        Stroke::new(1.0, HAIRLINE_STRONG)
    };
    painter.rect(rect, CornerRadius::same(7), fill, stroke, StrokeKind::Inside);
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    painter.galley(pos.min, galley, text_color);
    width
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PsShape {
    Cross,
    Circle,
    Square,
    Triangle,
}

pub(crate) fn paint_ps_shape(
    painter: &Painter,
    center: Pos2,
    r: f32,
    shape: PsShape,
    color: Color32,
) {
    let stroke = Stroke::new((r * 0.34).clamp(1.3, 2.2), color);
    match shape {
        PsShape::Cross => {
            painter.line_segment(
                [Pos2::new(center.x - r, center.y - r), Pos2::new(center.x + r, center.y + r)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(center.x + r, center.y - r), Pos2::new(center.x - r, center.y + r)],
                stroke,
            );
        }
        PsShape::Circle => {
            painter.circle_stroke(center, r, stroke);
        }
        PsShape::Square => {
            let rect = Rect::from_center_size(center, Vec2::splat(r * 1.9));
            painter.rect_stroke(rect, CornerRadius::same(1), stroke, StrokeKind::Middle);
        }
        PsShape::Triangle => {
            let pts = vec![
                Pos2::new(center.x, center.y - r * 1.05),
                Pos2::new(center.x + r * 1.05, center.y + r * 0.85),
                Pos2::new(center.x - r * 1.05, center.y + r * 0.85),
            ];
            painter.add(Shape::closed_line(pts, stroke));
        }
    }
}

/// Paint one compact bottom-bar action legend item (badge + description).
pub fn paint_legend_item(
    ui: &mut Ui,
    profile: ControllerProfile,
    cap: &str,
    description: &str,
    accent: Option<Color32>,
) {
    let is_ps_shape = profile == ControllerProfile::PlayStation
        && matches!(cap, "Cross" | "Circle" | "Square" | "Triangle");
    if is_ps_shape {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(20.0), egui::Sense::hover());
        let (shape, color) = match cap {
            "Cross" => (PsShape::Cross, PS_CROSS_BLUE),
            "Circle" => (PsShape::Circle, PS_CIRCLE_RED),
            "Square" => (PsShape::Square, PS_SQUARE_PINK),
            _ => (PsShape::Triangle, PS_TRIANGLE_GREEN),
        };
        ui.painter().circle(
            rect.center(),
            9.5,
            SURFACE_ELEVATED,
            Stroke::new(1.1, color.gamma_multiply(0.8)),
        );
        paint_ps_shape(ui.painter(), rect.center(), 4.5, shape, color);
    } else if cap.len() == 1 && profile != ControllerProfile::Keyboard {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(20.0), egui::Sense::hover());
        let ring = accent.unwrap_or(HAIRLINE_STRONG);
        ui.painter().circle(
            rect.center(),
            9.5,
            SURFACE_ELEVATED,
            Stroke::new(1.1, ring),
        );
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            cap,
            ui_semibold(10.5),
            accent.unwrap_or(TEXT),
        );
    } else {
        let galley = ui
            .painter()
            .layout_no_wrap(cap.to_owned(), mono_medium(10.5), TEXT_SECONDARY);
        let w = (galley.size().x + 12.0).max(24.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 20.0), egui::Sense::hover());
        ui.painter().rect(
            rect,
            CornerRadius::same(if profile == ControllerProfile::Keyboard { 5 } else { 9 }),
            SURFACE_ELEVATED,
            Stroke::new(1.0, accent.unwrap_or(HAIRLINE_STRONG)),
            StrokeKind::Inside,
        );
        let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
        ui.painter().galley(pos.min, galley, TEXT_SECONDARY);
    }
    ui.label(
        egui::RichText::new(description)
            .font(crate::couch::theme::ui_regular(12.0))
            .color(TEXT_SECONDARY),
    );
}

/// Small semantic badge pill (e.g. green `Auto`, amber `Active`, slate `Custom`).
pub fn paint_status_chip(
    ui: &mut Ui,
    label: &str,
    tone: StatusChipTone,
) {
    let (fill, stroke, text_color) = match tone {
        StatusChipTone::Auto => (
            Color32::from_rgba_unmultiplied(READY.r(), READY.g(), READY.b(), 28),
            Color32::from_rgba_unmultiplied(READY.r(), READY.g(), READY.b(), 110),
            READY,
        ),
        StatusChipTone::Active => (BUILDING, BUILDING, Color32::from_rgb(0x11, 0x13, 0x1A)),
        StatusChipTone::Muted => (RAISED, HAIRLINE_STRONG, TEXT_SECONDARY),
        StatusChipTone::Conflict => (
            Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 32),
            ALERT,
            ALERT,
        ),
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), ui_semibold(10.0), text_color);
    let size = Vec2::new(galley.size().x + 12.0, 18.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect(
        rect,
        CornerRadius::same(5),
        fill,
        Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    ui.painter().galley(pos.min, galley, text_color);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusChipTone {
    Auto,
    Active,
    Muted,
    Conflict,
}

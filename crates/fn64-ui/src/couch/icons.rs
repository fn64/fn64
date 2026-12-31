//! Crisp vector icons rendered directly via `egui::Painter` (Lucide ISC-style
//! 1.5 px stroke geometry, zero extra crate dependencies, sharp at 1.0× and 1.5×).

use egui::{Color32, CornerRadius, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, Vec2};

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Icon {
    Plus,
    Play,
    Users,
    Gamepad,
    Layers,
    ChevronRight,
    ChevronDown,
    ArrowLeft,
    Search,
    Lock,
    Volume,
    VolumeMuted,
    Check,
    Close,
}

/// Paint `icon` centered inside `rect` using `color`.
pub(crate) fn paint_icon(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let size = rect.width().min(rect.height());
    let origin = rect.center() - Vec2::splat(size * 0.5);
    let at = |x: f32, y: f32| Pos2::new(origin.x + x * size, origin.y + y * size);
    let stroke = Stroke::new((size * 0.105).clamp(1.2, 2.0), color);

    match icon {
        Icon::Plus => {
            painter.line_segment([at(0.5, 0.2), at(0.5, 0.8)], stroke);
            painter.line_segment([at(0.2, 0.5), at(0.8, 0.5)], stroke);
        }
        Icon::Play => {
            painter.add(Shape::convex_polygon(
                vec![at(0.28, 0.2), at(0.82, 0.5), at(0.28, 0.8)],
                color,
                Stroke::NONE,
            ));
        }
        Icon::Users => {
            painter.circle_stroke(at(0.38, 0.34), size * 0.14, stroke);
            painter.add(Shape::line(
                vec![
                    at(0.14, 0.80),
                    at(0.18, 0.64),
                    at(0.38, 0.58),
                    at(0.58, 0.64),
                    at(0.62, 0.80),
                ],
                stroke,
            ));
            painter.circle_stroke(at(0.68, 0.38), size * 0.11, stroke);
            painter.add(Shape::line(
                vec![at(0.64, 0.60), at(0.80, 0.66), at(0.86, 0.80)],
                stroke,
            ));
        }
        Icon::Gamepad => {
            let body = Rect::from_min_max(at(0.12, 0.28), at(0.88, 0.74));
            painter.rect_stroke(
                body,
                CornerRadius::same((size * 0.22) as u8),
                stroke,
                StrokeKind::Middle,
            );
            painter.line_segment([at(0.30, 0.42), at(0.30, 0.60)], stroke);
            painter.line_segment([at(0.21, 0.51), at(0.39, 0.51)], stroke);
            painter.circle_filled(at(0.64, 0.46), size * 0.055, color);
            painter.circle_filled(at(0.74, 0.56), size * 0.055, color);
        }
        Icon::Layers => {
            painter.add(Shape::closed_line(
                vec![
                    at(0.50, 0.16),
                    at(0.84, 0.36),
                    at(0.50, 0.56),
                    at(0.16, 0.36),
                ],
                stroke,
            ));
            painter.add(Shape::line(
                vec![at(0.16, 0.54), at(0.50, 0.74), at(0.84, 0.54)],
                stroke,
            ));
            painter.add(Shape::line(
                vec![at(0.16, 0.68), at(0.50, 0.88), at(0.84, 0.68)],
                stroke,
            ));
        }
        Icon::ChevronRight => {
            painter.add(Shape::line(
                vec![at(0.36, 0.22), at(0.66, 0.50), at(0.36, 0.78)],
                stroke,
            ));
        }
        Icon::ChevronDown => {
            painter.add(Shape::line(
                vec![at(0.24, 0.38), at(0.50, 0.66), at(0.76, 0.38)],
                stroke,
            ));
        }
        Icon::ArrowLeft => {
            painter.line_segment([at(0.24, 0.50), at(0.78, 0.50)], stroke);
            painter.add(Shape::line(
                vec![at(0.46, 0.26), at(0.22, 0.50), at(0.46, 0.74)],
                stroke,
            ));
        }
        Icon::Search => {
            painter.circle_stroke(at(0.44, 0.44), size * 0.25, stroke);
            painter.line_segment([at(0.63, 0.63), at(0.84, 0.84)], stroke);
        }
        Icon::Lock => {
            let body = Rect::from_min_max(at(0.20, 0.46), at(0.80, 0.86));
            painter.rect_stroke(
                body,
                CornerRadius::same((size * 0.14) as u8),
                stroke,
                StrokeKind::Middle,
            );
            painter.add(Shape::line(
                vec![
                    at(0.34, 0.46),
                    at(0.34, 0.30),
                    at(0.42, 0.18),
                    at(0.58, 0.18),
                    at(0.66, 0.30),
                    at(0.66, 0.46),
                ],
                stroke,
            ));
        }
        Icon::Volume => {
            painter.add(Shape::convex_polygon(
                vec![
                    at(0.16, 0.38),
                    at(0.34, 0.38),
                    at(0.56, 0.20),
                    at(0.56, 0.80),
                    at(0.34, 0.62),
                    at(0.16, 0.62),
                ],
                color,
                Stroke::NONE,
            ));
            painter.add(Shape::line(
                vec![at(0.68, 0.34), at(0.76, 0.50), at(0.68, 0.66)],
                stroke,
            ));
            painter.add(Shape::line(
                vec![at(0.79, 0.24), at(0.89, 0.50), at(0.79, 0.76)],
                stroke,
            ));
        }
        Icon::VolumeMuted => {
            painter.add(Shape::convex_polygon(
                vec![
                    at(0.16, 0.38),
                    at(0.34, 0.38),
                    at(0.54, 0.20),
                    at(0.54, 0.80),
                    at(0.34, 0.62),
                    at(0.16, 0.62),
                ],
                color,
                Stroke::NONE,
            ));
            painter.line_segment([at(0.66, 0.34), at(0.88, 0.66)], stroke);
            painter.line_segment([at(0.88, 0.34), at(0.66, 0.66)], stroke);
        }
        Icon::Check => {
            painter.add(Shape::line(
                vec![at(0.20, 0.54), at(0.42, 0.76), at(0.82, 0.26)],
                stroke,
            ));
        }
        Icon::Close => {
            painter.line_segment([at(0.24, 0.24), at(0.76, 0.76)], stroke);
            painter.line_segment([at(0.76, 0.24), at(0.24, 0.76)], stroke);
        }
    }
}

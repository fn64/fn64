//! The fn64 logomark — Concept A: Machined Aperture.
//!
//! Solid titanium-ivory N64 controller-port D-aperture silhouette punched with
//! three crisp dark vertical milled capsule cutouts, subtle top specular
//! chamfer, and recessed obsidian squircle tile. Scales cleanly from 16 px
//! header badges up to 1024 px splash/icon surfaces.

use egui::{Color32, CornerRadius, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, Vec2};

const UNIT: f32 = 180.0;
const CENTER: (f32, f32) = (90.0, 93.0);
const APERTURE_RADIUS: f32 = 54.0;
const APERTURE_FLOOR: f32 = 134.8;

/// Solid D-aperture outline in the 180-unit coordinate space, clockwise on screen.
fn aperture_outline() -> Vec<(f32, f32)> {
    const ARC_STEPS: usize = 44;
    let dy = APERTURE_FLOOR - CENTER.1;
    let drop = (dy / APERTURE_RADIUS).clamp(-1.0, 1.0).asin();
    let start = std::f32::consts::PI - drop;
    let sweep = std::f32::consts::PI + 2.0 * drop;
    (0..=ARC_STEPS)
        .map(|i| {
            let angle = start + sweep * i as f32 / ARC_STEPS as f32;
            (
                CENTER.0 + APERTURE_RADIUS * angle.cos(),
                CENTER.1 + APERTURE_RADIUS * angle.sin(),
            )
        })
        .collect()
}

/// Top specular chamfer arc inset slightly inside the D-aperture crown.
fn chamfer_arc() -> Vec<(f32, f32)> {
    const STEPS: usize = 28;
    let radius = APERTURE_RADIUS - 4.0;
    (0..=STEPS)
        .map(|i| {
            let angle = std::f32::consts::PI + std::f32::consts::PI * i as f32 / STEPS as f32;
            (
                CENTER.0 + radius * angle.cos(),
                (CENTER.1 - 1.5) + radius * angle.sin(),
            )
        })
        .collect()
}

/// Paint the Machined Aperture mark into the largest square centred in `rect`.
/// `mark` fills the solid D-aperture silhouette; `socket` paints the three
/// vertical milled capsule cutouts so they read as dark machined channels.
pub fn paint_controller_port(painter: &Painter, rect: Rect, mark: Color32, socket: Color32) {
    let size = rect.width().min(rect.height());
    let scale = size / UNIT;
    let origin = rect.center() - Vec2::splat(UNIT * 0.5 * scale);
    let at = |x: f32, y: f32| Pos2::new(origin.x + x * scale, origin.y + y * scale);

    // Solid titanium-ivory D-aperture silhouette.
    painter.add(Shape::convex_polygon(
        aperture_outline()
            .into_iter()
            .map(|(x, y)| at(x, y))
            .collect(),
        mark,
        Stroke::NONE,
    ));

    // Subtle top specular chamfer when large enough to resolve cleanly.
    if size >= 28.0 {
        painter.add(Shape::line(
            chamfer_arc().into_iter().map(|(x, y)| at(x, y)).collect(),
            Stroke::new(
                (2.0 * scale).max(0.8),
                Color32::from_rgba_unmultiplied(255, 255, 255, 165),
            ),
        ));
    }

    // Three dark vertical milled capsule cutouts (center capsule slightly taller).
    let capsules: [(f32, f32, f32, f32); 3] = [
        (57.0, 72.0, 15.0, 36.0),
        (82.5, 66.0, 15.0, 42.0),
        (108.0, 72.0, 15.0, 36.0),
    ];
    for (x, y, w, h) in capsules {
        let cap = Rect::from_min_max(at(x, y), at(x + w, y + h));
        let radius = ((w * 0.5 * scale).round() as u8).max(1);
        painter.rect_filled(cap, CornerRadius::same(radius), socket);
    }
}

/// Paint the full obsidian squircle app icon badge containing the Concept A
/// Machined Aperture mark, for top bars, headers, and splash screens.
pub fn paint_app_mark(painter: &Painter, rect: Rect) {
    let size = rect.width().min(rect.height());
    let square = Rect::from_center_size(rect.center(), Vec2::splat(size));
    let radius = ((size * 0.24).round() as u8).max(4);
    painter.rect(
        square,
        CornerRadius::same(radius),
        Color32::from_rgb(0x11, 0x14, 0x1C),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 40)),
        StrokeKind::Inside,
    );
    if size >= 44.0 {
        painter.circle_filled(
            square.center() + Vec2::new(0.0, size * 0.01),
            size * 0.37,
            Color32::from_rgba_unmultiplied(8, 10, 15, 148),
        );
    }
    let mark = Color32::from_rgb(0xF2, 0xF4, 0xF8);
    let cutout = Color32::from_rgb(0x0A, 0x0C, 0x11);
    paint_controller_port(painter, square, mark, cutout);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aperture_outline_stays_inside_tile_and_above_flat_floor() {
        for (x, y) in aperture_outline() {
            assert!(x >= 30.0 && x <= 150.0, "x out of bounds: {x}");
            assert!(y >= 35.0 && y <= APERTURE_FLOOR + 1e-3, "y out of bounds: {y}");
        }
    }
}

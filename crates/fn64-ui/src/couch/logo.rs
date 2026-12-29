//! The fn64 logomark: a front view of an N64 controller port.
//!
//! Geometry is transcribed from the project site's `favicon.svg` (64-unit
//! square): a disc, a D-shaped socket cut out of it, and three round pins.

use egui::{Color32, Painter, Pos2, Rect, Shape, Stroke, Vec2};

const CENTER: f32 = 32.0;
const BEZEL_RADIUS: f32 = 30.667;
const SOCKET_RADIUS: f32 = 23.446;
const PIN_RADIUS: f32 = 5.627;
const PIN_X: [f32; 3] = [17.464, 32.0, 46.536];
/// Lower-right end of the socket arc; the lower-left end mirrors it.
const ARC_END: (f32, f32) = (53.884, 40.414);
const SOCKET_FLOOR: f32 = 41.918;
/// Flat floor's end before it rounds up into the arc.
const FLOOR_END_X: f32 = 51.695;

/// Socket outline in the source's 64-unit space, clockwise on screen.
fn socket_outline() -> Vec<(f32, f32)> {
    const ARC_STEPS: usize = 40;
    const CORNER_STEPS: usize = 6;
    let drop = (ARC_END.1 - CENTER).atan2(ARC_END.0 - CENTER);
    let start = std::f32::consts::PI - drop;
    let sweep = std::f32::consts::PI + 2.0 * drop;
    let mut points: Vec<_> = (0..=ARC_STEPS)
        .map(|i| {
            let angle = start + sweep * i as f32 / ARC_STEPS as f32;
            (
                CENTER + SOCKET_RADIUS * angle.cos(),
                CENTER + SOCKET_RADIUS * angle.sin(),
            )
        })
        .collect();
    let corner = |from: (f32, f32), control: (f32, f32), to: (f32, f32), t: f32| {
        let u = 1.0 - t;
        (
            u * u * from.0 + 2.0 * u * t * control.0 + t * t * to.0,
            u * u * from.1 + 2.0 * u * t * control.1 + t * t * to.1,
        )
    };
    let right = (ARC_END, (53.2, SOCKET_FLOOR), (FLOOR_END_X, SOCKET_FLOOR));
    for i in 1..=CORNER_STEPS {
        points.push(corner(
            right.0,
            right.1,
            right.2,
            i as f32 / CORNER_STEPS as f32,
        ));
    }
    let mirror = |(x, y): (f32, f32)| (2.0 * CENTER - x, y);
    for i in 0..CORNER_STEPS {
        points.push(corner(
            mirror(right.2),
            mirror(right.1),
            mirror(right.0),
            i as f32 / CORNER_STEPS as f32,
        ));
    }
    points
}

/// Paint the mark into the largest square centred in `rect`. `socket` must be
/// the colour behind the mark so the cutout reads as a hole.
pub fn paint_controller_port(painter: &Painter, rect: Rect, mark: Color32, socket: Color32) {
    let scale = rect.width().min(rect.height()) / 64.0;
    let origin = rect.center() - Vec2::splat(CENTER * scale);
    let at = |x: f32, y: f32| Pos2::new(origin.x + x * scale, origin.y + y * scale);
    painter.circle_filled(at(CENTER, CENTER), BEZEL_RADIUS * scale, mark);
    painter.add(Shape::convex_polygon(
        socket_outline()
            .into_iter()
            .map(|(x, y)| at(x, y))
            .collect(),
        socket,
        Stroke::NONE,
    ));
    for x in PIN_X {
        painter.circle_filled(at(x, CENTER), PIN_RADIUS * scale, mark);
    }
}

/// Tile and inset from the desktop app icon's 1024-unit view box.
pub fn paint_app_mark(painter: &Painter, rect: Rect) {
    let scale = rect.width().min(rect.height()) / 1024.0;
    let square = |side| Rect::from_center_size(rect.center(), Vec2::splat(side * scale));
    let tile = Color32::from_rgb(12, 12, 13);
    painter.rect_filled(square(960.0), (220.0 * scale).round() as u8, tile);
    paint_controller_port(
        painter,
        square(640.0),
        Color32::from_rgb(247, 245, 239),
        tile,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_stays_inside_the_bezel_and_above_its_floor() {
        for (x, y) in socket_outline() {
            assert!((x - CENTER).hypot(y - CENTER) < BEZEL_RADIUS);
            assert!(y <= SOCKET_FLOOR + 1e-3);
        }
    }

    #[test]
    fn classic_app_mark_has_a_bezel_and_three_round_pins() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            paint_app_mark(
                ui.painter(),
                Rect::from_min_size(Pos2::ZERO, Vec2::splat(1024.0)),
            );
        });
        output.textures_delta.clear();
        let circles: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                Shape::Circle(c) => Some((c.center, c.radius)),
                _ => None,
            })
            .collect();
        assert_eq!(circles.len(), 4);
        for ((center, radius), (x, r)) in circles.into_iter().zip([
            (512.0, 306.67),
            (366.64, 56.27),
            (512.0, 56.27),
            (657.36, 56.27),
        ]) {
            assert!(center.distance(Pos2::new(x, 512.0)) < 0.01);
            assert!((radius - r).abs() < 0.01);
        }
    }
}

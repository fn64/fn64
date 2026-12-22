//! Deterministic placeholder cover art. Original geometry only: no cartridge
//! art, logos, or ROM-derived pixels.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Shape, Stroke};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverMotif {
    Bands,
    Rings,
    Peaks,
    Grid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverArt {
    pub base: Color32,
    pub accent: Color32,
    pub motif: CoverMotif,
}

/// The same seed always yields the same art.
pub fn cover_art(content_hash: &str, title: &str) -> CoverArt {
    let seed = if content_hash.is_empty() {
        title
    } else {
        content_hash
    };
    let digest = Sha256::digest(seed.as_bytes());
    let hue = f32::from(digest[0]) / 256.0;
    let shade =
        |h: f32, s: f32, v: f32| Color32::from(egui::ecolor::Hsva::new(h.fract(), s, v, 1.0));
    CoverArt {
        base: shade(hue, 0.65, 0.10 + f32::from(digest[1]) / 2550.0),
        accent: shade(hue + 0.08 + f32::from(digest[2]) / 1024.0, 0.70, 0.55),
        motif: match digest[3] % 4 {
            0 => CoverMotif::Bands,
            1 => CoverMotif::Rings,
            2 => CoverMotif::Peaks,
            _ => CoverMotif::Grid,
        },
    }
}

/// Up to two leading letters of the title's words.
fn initials(title: &str) -> String {
    title
        .split_whitespace()
        .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

pub(crate) fn paint_cover(painter: &Painter, rect: Rect, art: CoverArt, title: &str) {
    let painter = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
    painter.rect_filled(rect, CornerRadius::same(8), art.base);
    let (w, h) = (rect.width(), rect.height());
    let at = |x: f32, y: f32| Pos2::new(rect.left() + x * w, rect.top() + y * h);
    let soft = art.accent.gamma_multiply(0.55);
    match art.motif {
        CoverMotif::Bands => {
            for i in 0..3 {
                let y = 0.18 + 0.16 * i as f32;
                painter.line_segment(
                    [at(-0.1, y + 0.3), at(1.1, y - 0.1)],
                    Stroke::new(h * 0.05, soft),
                );
            }
        }
        CoverMotif::Rings => {
            for i in 1..=3 {
                painter.circle_stroke(
                    at(0.75, 0.28),
                    w * 0.17 * i as f32,
                    Stroke::new(w * 0.045, soft),
                );
            }
        }
        CoverMotif::Peaks => {
            for (cx, top) in [(0.3, 0.3), (0.72, 0.18)] {
                painter.add(Shape::convex_polygon(
                    vec![at(cx, top), at(cx + 0.4, 0.8), at(cx - 0.4, 0.8)],
                    soft,
                    Stroke::NONE,
                ));
            }
        }
        CoverMotif::Grid => {
            for row in 0..3 {
                for col in 0..3 {
                    painter.circle_filled(
                        at(0.22 + 0.28 * col as f32, 0.18 + 0.19 * row as f32),
                        w * if (row + col) % 2 == 0 { 0.09 } else { 0.045 },
                        soft,
                    );
                }
            }
        }
    }
    painter.text(
        at(0.08, 0.95),
        Align2::LEFT_BOTTOM,
        initials(title),
        FontId::proportional(h * 0.17),
        Color32::WHITE,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn art_is_deterministic_and_prefers_the_content_hash() {
        assert_eq!(cover_art("abc", "One"), cover_art("abc", "Two"));
        assert_eq!(cover_art("", "One"), cover_art("", "One"));
        assert_ne!(cover_art("", "One"), cover_art("", "Two"));
        assert_eq!(initials("super cool racer"), "SC");
        assert_eq!(initials("  "), "");
    }
}

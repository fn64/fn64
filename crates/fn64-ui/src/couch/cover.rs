//! Deterministic placeholder cover art. Original geometry only: no cartridge
//! art, logos, or ROM-derived pixels.

use std::collections::HashMap;

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Shape, Stroke};
use sha2::{Digest, Sha256};

use super::model::ThumbnailImage;

/// Per-view GPU texture cache for opt-in local custom cover PNGs so textures
/// upload only when a game's decoded cover content ID changes.
#[derive(Default)]
pub(super) struct CoverTextureCache {
    textures: HashMap<String, (u64, egui::TextureHandle)>,
}

impl std::fmt::Debug for CoverTextureCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoverTextureCache")
            .field("cached_covers", &self.textures.len())
            .finish()
    }
}

impl CoverTextureCache {
    pub(super) fn resolve(
        &mut self,
        ctx: &egui::Context,
        key: &str,
        image: ThumbnailImage<'_>,
    ) -> Option<egui::TextureId> {
        let expected = image.width as usize * image.height as usize * 4;
        if image.width == 0 || image.height == 0 || image.rgba.len() != expected {
            return None;
        }
        if let Some((cached_id, handle)) = self.textures.get(key) {
            if *cached_id == image.id {
                return Some(handle.id());
            }
        }
        let color = egui::ColorImage::from_rgba_unmultiplied(
            [image.width as usize, image.height as usize],
            image.rgba,
        );
        let handle = ctx.load_texture(
            format!("fn64-local-cover-{key}"),
            color,
            egui::TextureOptions::LINEAR,
        );
        let id = handle.id();
        self.textures.insert(key.to_owned(), (image.id, handle));
        Some(id)
    }
}

/// Compute an aspect-preserving (`contain`) destination rect inside `bounds`
/// so square, landscape, or portrait local covers never stretch.
pub(crate) fn aspect_fit_rect(bounds: Rect, img_w: u32, img_h: u32) -> Rect {
    if img_w == 0 || img_h == 0 || bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return bounds;
    }
    let scale = (bounds.width() / img_w as f32).min(bounds.height() / img_h as f32);
    let fitted = egui::vec2(img_w as f32 * scale, img_h as f32 * scale);
    Rect::from_center_size(bounds.center(), fitted)
}

/// Paint either an opt-in local custom cover raster (aspect-fit inside the card)
/// or fall back cleanly to deterministic procedural cover art.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_game_cover(
    ctx: &egui::Context,
    painter: &Painter,
    rect: Rect,
    cache: &mut CoverTextureCache,
    key: &str,
    custom_cover: Option<ThumbnailImage<'_>>,
    content_hash: &str,
    title: &str,
) {
    if let Some(image) = custom_cover {
        if let Some(tex_id) = cache.resolve(ctx, key, image) {
            let painter = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
            painter.rect_filled(rect, CornerRadius::same(8), Color32::from_rgb(18, 20, 26));
            let dest = aspect_fit_rect(rect, image.width, image.height);
            painter.image(
                tex_id,
                dest,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
            return;
        }
    }
    paint_cover(painter, rect, cover_art(content_hash, title), title);
}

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

    #[test]
    fn f8_aspect_fit_rect_preserves_image_aspect_without_stretching() {
        let card = Rect::from_min_size(Pos2::ZERO, egui::vec2(132.0, 176.0));
        let wide = aspect_fit_rect(card, 200, 100);
        assert!((wide.width() - 132.0).abs() < 0.01);
        assert!((wide.height() - 66.0).abs() < 0.01);
        assert!((wide.center().x - card.center().x).abs() < 0.01);
        assert!((wide.center().y - card.center().y).abs() < 0.01);

        let tall = aspect_fit_rect(card, 100, 200);
        assert!((tall.height() - 176.0).abs() < 0.01);
        assert!((tall.width() - 88.0).abs() < 0.01);
        assert!((tall.center().x - card.center().x).abs() < 0.01);
        assert!((tall.center().y - card.center().y).abs() < 0.01);
    }
}

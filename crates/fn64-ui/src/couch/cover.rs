//! Custom, downloaded and title-frame covers arrive as decoded RGBA pixels.
//! Original procedural geometry supplies the cover and palette when absent.

use std::collections::HashMap;
use std::time::Instant;

use egui::epaint::{Mesh, RectShape, Vertex};
use egui::{Align2, Color32, CornerRadius, Painter, Pos2, Rect, Shape, Stroke, StrokeKind};
use sha2::{Digest, Sha256};

use super::model::ThumbnailImage;
use super::theme::{display_font, CANVAS, HAIRLINE_STRONG, SURFACE};

const AMBIENT_W: usize = 64;
const AMBIENT_H: usize = 36;
const AMBIENT_CROSSFADE_SECS: f32 = 0.32;

/// 4×4 Bayer ordered dithering matrix normalized to `[-0.5, +0.5)` LSB to
/// eliminate 8-bit dark-gradient banding against `#06070A`.
const BAYER_4X4: [[f32; 4]; 4] = [
    [0.0 / 16.0 - 0.5, 8.0 / 16.0 - 0.5, 2.0 / 16.0 - 0.5, 10.0 / 16.0 - 0.5],
    [12.0 / 16.0 - 0.5, 4.0 / 16.0 - 0.5, 14.0 / 16.0 - 0.5, 6.0 / 16.0 - 0.5],
    [3.0 / 16.0 - 0.5, 11.0 / 16.0 - 0.5, 1.0 / 16.0 - 0.5, 9.0 / 16.0 - 0.5],
    [15.0 / 16.0 - 0.5, 7.0 / 16.0 - 0.5, 13.0 / 16.0 - 0.5, 5.0 / 16.0 - 0.5],
];

fn cover_size(image: ThumbnailImage<'_>) -> Option<[usize; 2]> {
    let (w, h) = (image.width as usize, image.height as usize);
    (w > 0 && h > 0 && w.checked_mul(h)?.checked_mul(4)? == image.rgba.len()).then_some([w, h])
}

/// Upload decoded cover pixels only when the game's content ID changes.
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
        let size = cover_size(image)?;
        if let Some((cached_id, handle)) = self.textures.get(key) {
            if *cached_id == image.id {
                return Some(handle.id());
            }
        }
        let color = egui::ColorImage::from_rgba_unmultiplied(size, image.rgba);
        let handle = ctx.load_texture(
            format!("fn64-cover-{key}"),
            color,
            egui::TextureOptions::LINEAR,
        );
        let id = handle.id();
        self.textures.insert(key.to_owned(), (image.id, handle));
        Some(id)
    }
}

/// Pre-blurred `64×36` Bayer-dithered ambient cinema backdrop with smooth
/// 320 ms crossfade when the focused library game changes.
#[derive(Default)]
pub(super) struct AmbientBackdropCache {
    current_key: Option<(String, Option<u64>)>,
    current: Option<egui::TextureHandle>,
    previous: Option<egui::TextureHandle>,
    transition_started: Option<Instant>,
}

impl std::fmt::Debug for AmbientBackdropCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AmbientBackdropCache")
            .field("current_key", &self.current_key)
            .field("has_current", &self.current.is_some())
            .finish()
    }
}

impl AmbientBackdropCache {
    /// Paint the seamless `64×36` Bayer-dithered ambient wash across `rect`
    /// reacting to the focused game's cover palette.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint(
        &mut self,
        ctx: &egui::Context,
        painter: &Painter,
        rect: Rect,
        game_id: &str,
        content_hash: &str,
        title: &str,
        custom_cover: Option<ThumbnailImage<'_>>,
    ) {
        let desired_key = (game_id.to_owned(), custom_cover.map(|c| c.id));
        if self.current_key.as_ref() != Some(&desired_key) {
            let (primary, secondary) = extract_ambient_colors(content_hash, title, custom_cover);
            let image = build_ambient_wash_image(primary, secondary);
            let handle = ctx.load_texture(
                format!("fn64-ambient-wash-{game_id}"),
                image,
                egui::TextureOptions::LINEAR,
            );
            self.previous = self.current.take();
            self.current = Some(handle);
            self.current_key = Some(desired_key);
            self.transition_started = Some(Instant::now());
        }

        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        let alpha = match self.transition_started {
            Some(started) if self.previous.is_some() => {
                let raw = (started.elapsed().as_secs_f32() / AMBIENT_CROSSFADE_SECS).clamp(0.0, 1.0);
                if raw < 1.0 {
                    ctx.request_repaint();
                } else {
                    self.previous = None;
                    self.transition_started = None;
                }
                // smoothstep(0, 1, raw)
                raw * raw * (3.0 - 2.0 * raw)
            }
            _ => 1.0,
        };

        if let Some(prev) = &self.previous {
            painter.image(prev.id(), rect, uv, Color32::WHITE);
        }
        if let Some(curr) = &self.current {
            let tint = Color32::from_rgba_unmultiplied(255, 255, 255, (alpha * 255.0).round() as u8);
            painter.image(curr.id(), rect, uv, tint);
        }
    }
}

fn cover_palette(image: ThumbnailImage<'_>) -> Option<([f32; 3], [f32; 3])> {
    let [width, height] = cover_size(image)?;
    let mut base = [0.0; 3];
    let mut weight = 0.0;
    // Keep opposing hues from averaging into gray. The strongest color family
    // lights the hero, while the overall average colors the softer second glow.
    let mut families = [([0.0; 3], 0.0f32); 3];
    let (cols, rows) = (width.min(17), height.min(17));
    for row in 0..rows {
        let y = (2 * row + 1) * height / (2 * rows);
        for col in 0..cols {
            let x = (2 * col + 1) * width / (2 * cols);
            let i = 4 * (y * width + x);
            let rgb = [image.rgba[i], image.rgba[i + 1], image.rgba[i + 2]];
            let alpha = f32::from(image.rgba[i + 3]) / 255.0;
            let strongest = (0..3).max_by_key(|&c| rgb[c]).unwrap();
            let spread = rgb[strongest] - *rgb.iter().min().unwrap();
            let chroma = alpha * f32::from(spread);
            let (sum, amount) = &mut families[strongest];
            for c in 0..3 {
                base[c] += f32::from(rgb[c]) * alpha;
                sum[c] += f32::from(rgb[c]) * chroma;
            }
            weight += alpha;
            *amount += chroma;
        }
    }
    if weight == 0.0 {
        return None;
    }
    let base = base.map(|c| c / weight);
    let (sum, amount) = families.into_iter().max_by(|a, b| a.1.total_cmp(&b.1))?;
    let accent = if amount > 0.0 { sum.map(|c| c / amount) } else { base };
    Some((accent, base))
}

fn extract_ambient_colors(
    content_hash: &str,
    title: &str,
    custom_cover: Option<ThumbnailImage<'_>>,
) -> ([f32; 3], [f32; 3]) {
    if let Some(colors) = custom_cover.and_then(cover_palette) {
        return colors;
    }
    let art = cover_art(content_hash, title);
    (
        [art.accent.r() as f32, art.accent.g() as f32, art.accent.b() as f32],
        [art.base.r() as f32, art.base.g() as f32, art.base.b() as f32],
    )
}

/// Build the `64×36` pre-blurred ambient backdrop with ±0.5 LSB Bayer ordered
/// dithering so dark gradients stay completely smooth without banding.
pub(crate) fn build_ambient_wash_image(primary: [f32; 3], secondary: [f32; 3]) -> egui::ColorImage {
    let bg = [CANVAS.r() as f32, CANVAS.g() as f32, CANVAS.b() as f32];
    let mut pixels = Vec::with_capacity(AMBIENT_W * AMBIENT_H * 4);

    for y in 0..AMBIENT_H {
        let v = (y as f32 + 0.5) / AMBIENT_H as f32;
        for x in 0..AMBIENT_W {
            let u = (x as f32 + 0.5) / AMBIENT_W as f32;
            // Warm glow focused behind the upper-right hero plate.
            let dx1 = (u - 0.78) * 1.15;
            let dy1 = (v - 0.22) * 1.45;
            let glow1 = (-(dx1 * dx1 + dy1 * dy1) * 3.1).exp() * 0.24;

            // Cool atmospheric counterweight drifting across upper-left hero.
            let dx2 = (u - 0.24) * 1.05;
            let dy2 = (v - 0.18) * 1.55;
            let glow2 = (-(dx2 * dx2 + dy2 * dy2) * 2.6).exp() * 0.20;

            // Soft fade to pure #06070A canvas toward the lower shelf and footer.
            let vertical_fade = (1.0 - ((v - 0.55) / 0.45).clamp(0.0, 1.0)).powf(1.5);
            let w1 = glow1 * vertical_fade;
            let w2 = glow2 * vertical_fade;
            let dither = BAYER_4X4[y & 3][x & 3];

            for c in 0..3 {
                let blended = bg[c] + (primary[c] - bg[c]) * w1 + (secondary[c] - bg[c]) * w2;
                let quantized = (blended + dither).clamp(0.0, 255.0).round() as u8;
                pixels.push(quantized);
            }
            pixels.push(255);
        }
    }

    egui::ColorImage::from_rgba_unmultiplied([AMBIENT_W, AMBIENT_H], &pixels)
}

/// Trim the longer source axis around its center, keeping the full card filled.
fn cover_uv(card: Rect, image: ThumbnailImage<'_>) -> Rect {
    let ratio = card.aspect_ratio() / (image.width as f32 / image.height as f32);
    let size = egui::vec2(ratio.min(1.0), ratio.recip().min(1.0));
    Rect::from_center_size(Pos2::new(0.5, 0.5), size)
}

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
    if !rect.intersect(painter.clip_rect()).is_positive() {
        return;
    }
    if let Some(image) = custom_cover {
        if let Some(tex_id) = cache.resolve(ctx, key, image) {
            let radius = CornerRadius::same(10);
            painter.rect_filled(rect, radius, SURFACE);
            painter.add(
                RectShape::filled(rect, radius, Color32::WHITE)
                    .with_texture(tex_id, cover_uv(rect, image)),
            );
            painter.rect_stroke(
                rect,
                radius,
                Stroke::new(1.0, HAIRLINE_STRONG),
                StrokeKind::Inside,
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

/// Curated cinema-grade dark palettes paired with harmonious horizon accents so
/// procedural covers always look intentional and gallery-grade on `#06070A`.
const PALETTES: [(Color32, Color32); 6] = [
    // Alpenglow dusk: twilight indigo + warm amber sun
    (
        Color32::from_rgb(0x28, 0x26, 0x42),
        Color32::from_rgb(0xD8, 0x8A, 0x5B),
    ),
    // Aether cobalt: deep sapphire + glacial cyan
    (
        Color32::from_rgb(0x13, 0x2E, 0x4E),
        Color32::from_rgb(0x6D, 0xB9, 0xE8),
    ),
    // Cinder vale: smoked burgundy + copper glow
    (
        Color32::from_rgb(0x3D, 0x1D, 0x1D),
        Color32::from_rgb(0xC9, 0x6A, 0x4B),
    ),
    // Vespera circuit: deep pine + seafoam luminous curve
    (
        Color32::from_rgb(0x12, 0x35, 0x2E),
        Color32::from_rgb(0x62, 0xC6, 0xA8),
    ),
    // Kestrel spire: midnight violet + lunar silver-indigo
    (
        Color32::from_rgb(0x22, 0x24, 0x52),
        Color32::from_rgb(0x9E, 0xA6, 0xE0),
    ),
    // Boreal harbor: slate fjord + warm alabaster moon
    (
        Color32::from_rgb(0x19, 0x34, 0x40),
        Color32::from_rgb(0xC7, 0xBC, 0xA2),
    ),
];

/// The same seed always yields the same art.
pub fn cover_art(content_hash: &str, title: &str) -> CoverArt {
    let seed = if content_hash.is_empty() {
        title
    } else {
        content_hash
    };
    let digest = Sha256::digest(seed.as_bytes());
    let (base, accent) = PALETTES[(digest[0] as usize) % PALETTES.len()];
    // Subtle deterministic tint variation so sibling games with the same
    // palette family still read as distinct titles.
    let shift = |c: Color32, delta: i16| -> Color32 {
        Color32::from_rgb(
            (c.r() as i16 + delta).clamp(8, 250) as u8,
            (c.g() as i16 + delta / 2).clamp(8, 250) as u8,
            (c.b() as i16 - delta / 2).clamp(8, 250) as u8,
        )
    };
    let delta = (digest[1] as i16 % 19) - 9;
    CoverArt {
        base: shift(base, delta),
        accent: shift(accent, -delta),
        motif: match digest[3] % 4 {
            0 => CoverMotif::Bands,
            1 => CoverMotif::Rings,
            2 => CoverMotif::Peaks,
            _ => CoverMotif::Grid,
        },
    }
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgba_premultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

fn bilinear_color(
    tl: Color32,
    tr: Color32,
    bl: Color32,
    br: Color32,
    u: f32,
    v: f32,
) -> Color32 {
    let top = lerp_color(tl, tr, u);
    let bot = lerp_color(bl, br, u);
    lerp_color(top, bot, v)
}

pub(super) fn paint_gradient_quad(
    painter: &Painter,
    rect: Rect,
    radius: f32,
    top_left: Color32,
    top_right: Color32,
    bottom_left: Color32,
    bottom_right: Color32,
) {
    let r = radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
    let mut ring = Vec::with_capacity(28);
    const SEG: usize = 6;
    let corners = [
        (Pos2::new(rect.right() - r, rect.top() + r), -std::f32::consts::FRAC_PI_2, 0.0),
        (Pos2::new(rect.right() - r, rect.bottom() - r), 0.0, std::f32::consts::FRAC_PI_2),
        (Pos2::new(rect.left() + r, rect.bottom() - r), std::f32::consts::FRAC_PI_2, std::f32::consts::PI),
        (Pos2::new(rect.left() + r, rect.top() + r), std::f32::consts::PI, 1.5 * std::f32::consts::PI),
    ];
    for (center, a0, a1) in corners {
        for i in 0..=SEG {
            let a = a0 + (a1 - a0) * (i as f32 / SEG as f32);
            ring.push(Pos2::new(center.x + r * a.cos(), center.y + r * a.sin()));
        }
    }

    let mut mesh = Mesh::default();
    let uv = Pos2::ZERO;
    let center = rect.center();
    mesh.vertices.push(Vertex {
        pos: center,
        uv,
        color: bilinear_color(top_left, top_right, bottom_left, bottom_right, 0.5, 0.5),
    });
    let inv_w = 1.0 / rect.width().max(1.0);
    let inv_h = 1.0 / rect.height().max(1.0);
    for pos in &ring {
        let u = ((pos.x - rect.left()) * inv_w).clamp(0.0, 1.0);
        let v = ((pos.y - rect.top()) * inv_h).clamp(0.0, 1.0);
        mesh.vertices.push(Vertex {
            pos: *pos,
            uv,
            color: bilinear_color(top_left, top_right, bottom_left, bottom_right, u, v),
        });
    }
    let n = ring.len() as u32;
    for i in 0..n {
        let next = (i + 1) % n;
        mesh.indices.extend_from_slice(&[0, 1 + i, 1 + next]);
    }
    painter.add(Shape::mesh(mesh));
}

/// Format a crisp tracked uppercase imprint for procedural covers.
fn cover_imprint(title: &str, wide: bool) -> String {
    let upper = title.trim().to_uppercase();
    let max_chars = if wide { 24 } else { 14 };
    if upper.chars().count() <= max_chars {
        upper
    } else {
        let mut s: String = upper.chars().take(max_chars - 1).collect();
        s.push('…');
        s
    }
}

/// Paint aspect-ratio-aware procedural cover art strictly
/// using native `egui::Painter` primitives and 4-vertex `egui::Mesh` gradients.
pub(crate) fn paint_cover(painter: &Painter, rect: Rect, art: CoverArt, title: &str) {
    let clip = rect.intersect(painter.clip_rect());
    if !clip.is_positive() {
        return;
    }
    let painter = painter.with_clip_rect(clip);
    let radius = CornerRadius::same(10);
    let (w, h) = (rect.width(), rect.height());
    let wide = rect.aspect_ratio() > 1.15;
    let at = |x: f32, y: f32| Pos2::new(rect.left() + x * w, rect.top() + y * h);

    // Rich diagonal rounded-rect gradient background.
    let deep = lerp_color(CANVAS, art.base, 0.45);
    let top_left = lerp_color(art.base, CANVAS, 0.15);
    let top_right = lerp_color(art.base, art.accent, 0.42);
    let bottom_right = lerp_color(CANVAS, art.base, 0.25);
    paint_gradient_quad(&painter, rect, 10.0, top_left, top_right, deep, bottom_right);

    let shadow_ridge = Color32::from_rgba_unmultiplied(10, 12, 20, 220);
    let mid_ridge = lerp_color(art.base, Color32::from_rgb(0x10, 0x12, 0x1A), 0.55);
    let glow_disc = lerp_color(art.accent, Color32::from_rgb(0xF8, 0xEE, 0xD8), 0.55);

    match art.motif {
        CoverMotif::Peaks => {
            // Warm horizon orb.
            let orb_pos = if wide { at(0.72, 0.46) } else { at(0.68, 0.36) };
            let orb_r = w.min(h) * if wide { 0.14 } else { 0.17 };
            painter.circle_filled(orb_pos, orb_r * 1.45, art.accent.gamma_multiply(0.18));
            painter.circle_filled(orb_pos, orb_r, glow_disc);

            // Back ridge silhouette.
            painter.add(Shape::convex_polygon(
                vec![at(-0.05, 1.0), at(0.28, 0.46), at(0.62, 1.0)],
                mid_ridge,
                Stroke::NONE,
            ));
            painter.add(Shape::convex_polygon(
                vec![at(0.35, 1.0), at(0.76, 0.40), at(1.08, 1.0)],
                lerp_color(mid_ridge, art.accent, 0.18),
                Stroke::NONE,
            ));
            // Foreground dark mountain range.
            painter.add(Shape::convex_polygon(
                vec![at(-0.08, 1.02), at(0.18, 0.62), at(0.48, 1.02)],
                shadow_ridge,
                Stroke::NONE,
            ));
            painter.add(Shape::convex_polygon(
                vec![at(0.22, 1.02), at(0.64, 0.54), at(1.06, 1.02)],
                shadow_ridge,
                Stroke::NONE,
            ));
            // Luminous sweeping horizon road/arc.
            let road_pts: Vec<Pos2> = (0..=16)
                .map(|i| {
                    let t = i as f32 / 16.0;
                    let x = 0.28 + t * 0.40;
                    let y = 1.02 - t * t * 0.26;
                    at(x, y)
                })
                .collect();
            painter.add(Shape::line(
                road_pts,
                Stroke::new((h * 0.015).clamp(1.2, 3.0), glow_disc.gamma_multiply(0.85)),
            ));
        }
        CoverMotif::Rings => {
            let center = at(0.50, 0.52);
            let rx = w * if wide { 0.24 } else { 0.36 };
            let ry = h * if wide { 0.22 } else { 0.14 };
            let tilt: f32 = -0.38;
            let (sin_t, cos_t) = tilt.sin_cos();

            // Outer subtle halo circle.
            painter.circle_stroke(
                center,
                w.min(h) * 0.32,
                Stroke::new(1.0, art.accent.gamma_multiply(0.22)),
            );
            painter.circle_stroke(
                center,
                w.min(h) * 0.21,
                Stroke::new(1.0, art.accent.gamma_multiply(0.32)),
            );
            // Tilted orbital ellipse.
            let orbit: Vec<Pos2> = (0..48)
                .map(|i| {
                    let a = std::f32::consts::TAU * i as f32 / 48.0;
                    let lx = rx * a.cos();
                    let ly = ry * a.sin();
                    Pos2::new(
                        center.x + lx * cos_t - ly * sin_t,
                        center.y + lx * sin_t + ly * cos_t,
                    )
                })
                .collect();
            painter.add(Shape::closed_line(
                orbit,
                Stroke::new((w.min(h) * 0.014).clamp(1.2, 2.4), glow_disc.gamma_multiply(0.85)),
            ));
            // Core planet ring & bright satellite dot.
            painter.circle_stroke(
                center,
                w.min(h) * 0.095,
                Stroke::new(1.5, glow_disc.gamma_multiply(0.75)),
            );
            let sat_a = 0.65_f32;
            let sx = rx * sat_a.cos();
            let sy = ry * sat_a.sin();
            painter.circle_filled(
                Pos2::new(center.x + sx * cos_t - sy * sin_t, center.y + sx * sin_t + sy * cos_t),
                (w.min(h) * 0.032).clamp(2.5, 5.5),
                Color32::from_rgb(0xF5, 0xF6, 0xF8),
            );
        }
        CoverMotif::Bands => {
            // Luminous orb ring above flowing atmospheric wave bands.
            painter.circle_stroke(
                at(0.68, 0.34),
                w.min(h) * 0.11,
                Stroke::new(1.4, glow_disc.gamma_multiply(0.75)),
            );
            for (layer, y_base, amp, thickness, alpha) in [
                (0.0_f32, 0.60, 0.08, 0.032, 0.72),
                (1.1_f32, 0.69, 0.06, 0.016, 0.40),
                (2.0_f32, 0.79, 0.04, 0.010, 0.22),
            ] {
                let pts: Vec<Pos2> = (0..=28)
                    .map(|i| {
                        let t = i as f32 / 28.0;
                        let wave = (t * std::f32::consts::TAU * 0.85 + layer).sin() * amp;
                        at(t, y_base + wave)
                    })
                    .collect();
                painter.add(Shape::line(
                    pts,
                    Stroke::new(
                        (h * thickness).clamp(1.2, 6.0),
                        glow_disc.gamma_multiply(alpha),
                    ),
                ));
            }
        }
        CoverMotif::Grid => {
            // Architectural monolith columns & prism horizon reflection.
            let horizon = 0.72;
            painter.rect_filled(
                Rect::from_min_max(at(0.0, horizon), at(1.0, 1.0)),
                CornerRadius::ZERO,
                shadow_ridge,
            );
            // Stepped monolith silhouettes.
            let left_col = Rect::from_min_max(at(0.22, 0.48), at(0.37, 0.96));
            let center_col = Rect::from_min_max(at(0.41, 0.30), at(0.59, 0.96));
            let right_col = Rect::from_min_max(at(0.63, 0.44), at(0.78, 0.96));
            painter.rect_filled(left_col, CornerRadius::ZERO, shadow_ridge);
            painter.rect_filled(center_col, CornerRadius::ZERO, shadow_ridge);
            painter.rect_filled(right_col, CornerRadius::ZERO, shadow_ridge);
            // Illuminated spire crown.
            painter.add(Shape::convex_polygon(
                vec![at(0.50, 0.17), at(0.59, 0.30), at(0.41, 0.30)],
                glow_disc,
                Stroke::NONE,
            ));
            // Subtle reflection hairlines on dark water plane.
            for (y, span) in [(0.79, 0.24), (0.85, 0.16), (0.91, 0.09)] {
                painter.line_segment(
                    [at(0.50 - span, y), at(0.50 + span, y)],
                    Stroke::new(1.0, glow_disc.gamma_multiply(0.38)),
                );
            }
        }
    }

    // Editorial uppercase title imprint (only when card is large enough to stay crisp).
    if w >= 68.0 && h >= 68.0 {
        let imprint = cover_imprint(title, wide);
        if !imprint.is_empty() {
            let font_size = (w.min(h) * 0.072).clamp(9.5, 13.0);
            let (pos, align) = if wide {
                (
                    Pos2::new(rect.left() + 14.0, rect.bottom() - 12.0),
                    Align2::LEFT_BOTTOM,
                )
            } else {
                (
                    Pos2::new(rect.left() + 10.0, rect.top() + 10.0),
                    Align2::LEFT_TOP,
                )
            };
            painter.text(
                pos,
                align,
                imprint,
                display_font(font_size),
                Color32::from_rgba_unmultiplied(245, 246, 248, 215),
            );
        }
    }

    // Subtle dark outer mask corners + crisp 1 px hairline border.
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, HAIRLINE_STRONG),
        StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hero_wash_preserves_transparency_over_the_artwork() {
        let clear = Color32::TRANSPARENT;
        let sample = |x| bilinear_color(CANVAS, clear, CANVAS, clear, x, 0.5);
        assert_eq!(sample(1.), clear);
        assert_eq!(sample(0.5).a(), 128);
        assert_eq!(sample(0.), CANVAS);
    }

    #[test]
    fn art_is_deterministic_and_prefers_the_content_hash() {
        assert_eq!(cover_art("abc", "One"), cover_art("abc", "Two"));
        assert_eq!(cover_art("", "One"), cover_art("", "One"));
        assert_ne!(cover_art("", "One"), cover_art("", "Two"));
    }

    #[test]
    fn ambient_wash_generates_exact_64x36_dithered_image() {
        let img = build_ambient_wash_image([216.0, 138.0, 91.0], [40.0, 38.0, 66.0]);
        assert_eq!(img.size, [AMBIENT_W, AMBIENT_H]);
        assert_eq!(img.pixels.len(), AMBIENT_W * AMBIENT_H);
        // Bottom-left edge fades nearly to pure #06070A canvas.
        let bottom_left = img.pixels[(AMBIENT_H - 1) * AMBIENT_W];
        assert!(bottom_left.r() <= CANVAS.r() + 2);
        assert!(bottom_left.g() <= CANVAS.g() + 2);
        assert!(bottom_left.b() <= CANVAS.b() + 2);
        // Upper-right hero hotspot carries visible warm lift above canvas.
        let hotspot = img.pixels[7 * AMBIENT_W + 50];
        assert!(hotspot.r() > CANVAS.r() + 10);
    }

    #[test]
    fn real_cover_fills_the_rounded_card_with_a_centered_undistorted_crop() {
        let ctx = egui::Context::default();
        let mut cache = CoverTextureCache::default();
        let card = Rect::from_min_size(Pos2::new(12.0, 12.0), egui::vec2(132.0, 176.0));
        for (id, width, height) in [(1, 200, 100), (2, 100, 200), (3, 3, 4)] {
            let image = ThumbnailImage {
                id,
                width,
                height,
                rgba: &vec![255; (width * height * 4) as usize],
            };
            let mut frame = ctx.run_ui(egui::RawInput::default(), |ui| {
                paint_game_cover(&ctx, ui.painter(), card, &mut cache, "a", Some(image), "a", "");
            });
            frame.textures_delta.clear();
            let (bounds, uv) = frame.shapes.iter().find_map(|s| match &s.shape {
                Shape::Rect(r) => r.brush.as_ref().map(|b| (r.rect, b.uv)),
                _ => None,
            }).expect("rounded textured card");
            assert_eq!(bounds, card);
            assert_eq!(uv.center(), Pos2::new(0.5, 0.5));
            assert_eq!(uv.width().max(uv.height()), 1.0);
            let aspect = uv.width() * width as f32 / (uv.height() * height as f32);
            assert!((aspect - card.aspect_ratio()).abs() < 1e-5);
        }
    }

    #[test]
    fn invalid_pixels_keep_the_procedural_palette() {
        for width in [0, 1, u32::MAX] {
            let image = ThumbnailImage { id: 1, width, height: u32::MAX, rgba: &[] };
            assert!(cover_size(image).is_none());
            assert_eq!(
                extract_ambient_colors("a", "", Some(image)),
                extract_ambient_colors("a", "", None)
            );
        }
    }

    #[test]
    fn tint_samples_the_visible_image_and_ignores_transparent_rgb() {
        let mut rgba = [12, 90, 220, 255].repeat(32 * 32);
        for pixel in rgba.chunks_exact_mut(4).step_by(4) {
            pixel.copy_from_slice(&[245, 20, 10, 0]);
        }
        let cover = ThumbnailImage { id: 1, width: 32, height: 32, rgba: &rgba };
        let (accent, base) = extract_ambient_colors("", "", Some(cover));
        assert_eq!(accent, [12.0, 90.0, 220.0]);
        assert_eq!(base, accent);
    }
}

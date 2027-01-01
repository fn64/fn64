//! Player-facing identity for one canonical N64 cartridge. The runtime and the
//! app-bundle exporter use the same title, content digest, and RGBA raster.

use std::path::Path;
use std::sync::Arc;

use egui::epaint::text::{Fonts, TextOptions};
use egui::{Color32, FontDefinitions, FontId};
use sha2::{Digest, Sha256};

/// Maximum local custom cover PNG file size (8 MiB) accepted off-disk.
#[allow(dead_code)]
pub const MAX_LOCAL_COVER_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum source dimensions accepted for a local custom cover PNG.
#[allow(dead_code)]
pub const MAX_LOCAL_COVER_SOURCE_DIM: u32 = 2048;
/// Maximum raster edge after bounded downsampling for home shelf covers.
#[allow(dead_code)]
pub const MAX_LOCAL_COVER_RENDER_DIM: u32 = 256;

/// Decoded opt-in local custom cover raster ready to pass to `fn64-ui`.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCoverImage {
    /// Deterministic content ID so `fn64-ui` uploads GPU textures only on change.
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

/// Decode and bound an opt-in local PNG cover file strictly from disk.
/// Performs zero network I/O; returns `Err` for missing, oversized, or
/// malformed files so callers fall back cleanly to procedural cover art.
#[allow(dead_code)]
pub fn decode_local_cover_png(path: &Path) -> Result<LocalCoverImage, String> {
    let meta = std::fs::metadata(path)
        .map_err(|error| format!("cannot read cover {}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("cover path {} is not a regular file", path.display()));
    }
    if meta.len() == 0 || meta.len() > MAX_LOCAL_COVER_FILE_BYTES {
        return Err(format!(
            "cover {} size {} bytes exceeds local cover limit ({} bytes)",
            path.display(),
            meta.len(),
            MAX_LOCAL_COVER_FILE_BYTES
        ));
    }
    let bytes = std::fs::read(path)
        .map_err(|error| format!("cannot read cover {}: {error}", path.display()))?;
    decode_local_cover_png_bytes(&bytes)
        .map_err(|error| format!("invalid local cover {}: {error}", path.display()))
}

/// Pure decoder for opt-in local cover PNG bytes with bounded dimensions.
#[allow(dead_code)]
pub fn decode_local_cover_png_bytes(bytes: &[u8]) -> Result<LocalCoverImage, String> {
    let decoded = fn64_render_wgpu::texture_pack::decode_png(bytes)
        .map_err(|error| error.to_string())?;
    let src_w = decoded.width();
    let src_h = decoded.height();
    if src_w == 0
        || src_h == 0
        || src_w > MAX_LOCAL_COVER_SOURCE_DIM
        || src_h > MAX_LOCAL_COVER_SOURCE_DIM
    {
        return Err(format!(
            "unsupported cover dimensions {src_w}x{src_h} (must be 1..={MAX_LOCAL_COVER_SOURCE_DIM})"
        ));
    }
    let (width, height, rgba) = downsample_rgba_if_needed(
        src_w,
        src_h,
        decoded.rgba8().to_vec(),
        MAX_LOCAL_COVER_RENDER_DIM,
    );
    let mut hasher = Sha256::new();
    hasher.update(b"fn64.local-cover.v1");
    hasher.update(width.to_be_bytes());
    hasher.update(height.to_be_bytes());
    hasher.update(&rgba);
    let digest = hasher.finalize();
    let id = u64::from_le_bytes(digest[..8].try_into().expect("8 digest bytes"));
    // Keep id non-zero so 0 stays reserved as empty/sentinel if needed.
    let id = if id == 0 { 1 } else { id };
    Ok(LocalCoverImage {
        id,
        width,
        height,
        rgba: Arc::from(rgba),
    })
}

#[allow(dead_code)]
fn downsample_rgba_if_needed(
    src_w: u32,
    src_h: u32,
    src: Vec<u8>,
    max_edge: u32,
) -> (u32, u32, Vec<u8>) {
    let longest = src_w.max(src_h);
    if longest <= max_edge {
        return (src_w, src_h, src);
    }
    let dst_w = ((u64::from(src_w) * u64::from(max_edge)) / u64::from(longest)).max(1) as u32;
    let dst_h = ((u64::from(src_h) * u64::from(max_edge)) / u64::from(longest)).max(1) as u32;
    let mut dst = vec![0u8; dst_w as usize * dst_h as usize * 4];
    for dy in 0..dst_h {
        let y0 = (u64::from(dy) * u64::from(src_h) / u64::from(dst_h)) as u32;
        let y1 = ((u64::from(dy + 1) * u64::from(src_h) / u64::from(dst_h)) as u32)
            .max(y0 + 1)
            .min(src_h);
        for dx in 0..dst_w {
            let x0 = (u64::from(dx) * u64::from(src_w) / u64::from(dst_w)) as u32;
            let x1 = ((u64::from(dx + 1) * u64::from(src_w) / u64::from(dst_w)) as u32)
                .max(x0 + 1)
                .min(src_w);
            let mut sums = [0u64; 4];
            let mut count = 0u64;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let off = (sy as usize * src_w as usize + sx as usize) * 4;
                    for c in 0..4 {
                        sums[c] += u64::from(src[off + c]);
                    }
                    count += 1;
                }
            }
            let out = (dy as usize * dst_w as usize + dx as usize) * 4;
            let count = count.max(1);
            for c in 0..4 {
                dst[out + c] = ((sums[c] + count / 2) / count) as u8;
            }
        }
    }
    (dst_w, dst_h, dst)
}

pub struct GameIdentity {
    title: String,
    bundle_name: String,
    digest: [u8; 32],
    id: String,
}

impl GameIdentity {
    #[cfg(test)]
    fn from_rom(rom: &[u8]) -> Result<Self, &'static str> {
        Self::from_rom_with_title(rom, None)
    }

    pub fn from_rom_with_title(rom: &[u8], configured: Option<&str>) -> Result<Self, &'static str> {
        Self::from_rom_with_resolved_title(rom, configured, |_| None)
    }

    /// Construct player-facing identity for a canonical big-endian ROM,
    /// consulting `resolve_curated` with the normalized SHA-256 hex digest when
    /// no explicit `configured` title override was supplied.
    pub fn from_rom_with_resolved_title<F>(
        rom: &[u8],
        configured: Option<&str>,
        resolve_curated: F,
    ) -> Result<Self, &'static str>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        if rom.len() < 0x40 || !rom.len().is_multiple_of(4) || rom[..4] != [0x80, 0x37, 0x12, 0x40]
        {
            return Err("expected a word-aligned, big-endian N64 ROM with a complete header");
        }
        let digest = Sha256::digest(rom);
        let id = format!("{digest:x}");
        let hash: [u8; 32] = digest.into();
        let chosen = configured
            .map(clean_title)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                resolve_curated(&id)
                    .map(|s| clean_title(&s))
                    .filter(|s| !s.is_empty())
            });
        let title_source = chosen.unwrap_or_else(|| {
            // Decode the 20-byte N64 cartridge header using Shift-JIS + NFKC so
            // Japanese half-width katakana and fullwidth Latin titles render cleanly.
            let header = fn64_rom_intake::decode_n64_header_title(&rom[0x20..0x34]);
            crate::display_title::clean_display_title(&header)
        });
        Ok(Self::from_parts(&title_source, hash, id))
    }

    /// Construct player-facing identity for a launched ROM against the active
    /// `Knobs` and `ProfilePaths`.
    ///
    /// Title precedence:
    /// 1. Explicit `configured` override (e.g. build-time linked app title)
    /// 2. Session `[game.<sha256>] title` override from `knobs.games`
    ///    (covers `--config` overrides as well as loaded profile `fn64.toml`)
    /// 3. Exact-SHA256 curated profile metadata (`fn64.toml` -> cached
    ///    `art-manifest.json` -> installed homebrew metadata in `library-index.json`)
    /// 4. Cleaned N64 cartridge header (`0x20..0x34`)
    #[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
    pub fn for_launch(
        rom: &[u8],
        configured: Option<&str>,
        knobs: &crate::cli::Knobs,
        profile_paths: &crate::profile_paths::ProfilePaths,
    ) -> Result<Self, &'static str> {
        Self::from_rom_with_resolved_title(rom, configured, |sha| {
            let from_knobs = knobs
                .games
                .get(sha)
                .and_then(|game| game.title.as_deref())
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            if from_knobs.is_some() {
                return from_knobs;
            }
            #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
            {
                let sha1 = crate::box_art::catalog_sha1(rom);
                crate::rom_shelf::curated_title_for_rom(profile_paths, sha, Some(&sha1))
            }
            #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
            {
                crate::video_config::load_game_library_metadata(profile_paths.config_dir(), sha)
                    .title
            }
        })
    }

    /// Construct player-facing identity purely from a compiled `TitleManifest`'s
    /// baked title and normalized ROM SHA-256 — zero ROM bytes required.
    pub fn from_manifest_title_and_sha(title: &str, sha256_hex: &str) -> Result<Self, &'static str> {
        if !fn64_boot_harness::is_valid_sha256_hex(sha256_hex) {
            return Err("expected 64 lowercase hex digits for normalized ROM SHA-256");
        }
        let mut digest = [0u8; 32];
        for (i, slot) in digest.iter_mut().enumerate() {
            let pair = &sha256_hex[i * 2..i * 2 + 2];
            *slot = u8::from_str_radix(pair, 16)
                .map_err(|_| "invalid hex byte in normalized ROM SHA-256")?;
        }
        Ok(Self::from_parts(title, digest, sha256_hex.to_owned()))
    }

    fn from_parts(raw_title: &str, digest: [u8; 32], id: String) -> Self {
        let cleaned = clean_title(raw_title);
        let fallback = || format!("N64 Game {}", &id[..8]);
        let title = if cleaned.is_empty() { fallback() } else { cleaned };
        // Limit the component by encoded bytes so there is room for ".app" on
        // filesystems with 255-byte component limits; never cut a character.
        let mut bundle_name = String::new();
        for c in title.chars() {
            let c = if c.is_alphanumeric() || matches!(c, '-' | '_' | '\'') {
                c
            } else {
                ' '
            };
            if c == ' ' && (bundle_name.is_empty() || bundle_name.ends_with(' ')) {
                continue;
            }
            if bundle_name.len() + c.len_utf8() > 200 {
                break;
            }
            bundle_name.push(c);
        }
        let bundle_name = bundle_name.trim_end().to_owned();
        Self {
            title,
            bundle_name: if bundle_name.is_empty() {
                fallback()
            } else {
                bundle_name
            },
            digest,
            id,
        }
    }

    pub fn display_title(&self) -> &str {
        &self.title
    }
    pub fn bundle_name(&self) -> &str {
        &self.bundle_name
    }
    pub fn id(&self) -> &str {
        &self.id
    }

    fn monogram(&self) -> String {
        let mut words = self
            .title
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty());
        let Some(first) = words.next() else {
            return self.id[..2].to_ascii_uppercase();
        };
        let mut letters = first.chars();
        let a = letters.next().expect("nonempty word");
        let b = words
            .next()
            .and_then(|word| word.chars().next())
            .or_else(|| letters.next());
        std::iter::once(a)
            .chain(b)
            .flat_map(char::to_uppercase)
            .take(2)
            .collect()
    }

    /// Square, top-left-origin straight-alpha RGBA8888. Rasterize `egui`'s
    /// default bundled font for Latin titles with OS Japanese/CJK fallback
    /// appended last, independent of display DPI.
    pub fn icon_rgba(&self, size: u32) -> Vec<u8> {
        let font_defs = fn64_ui::couch::default_font_definitions_with_cjk_fallback();
        self.icon_rgba_with_fonts(size, &font_defs)
    }

    fn icon_rgba_with_fonts(&self, size: u32, font_defs: &FontDefinitions) -> Vec<u8> {
        assert!(size > 0, "an app icon must have a nonzero size");
        let short = self.monogram();
        // Annual titles retain their edition on the cartridge label at Dock sizes.
        let (caption, mark) = self
            .title
            .rsplit_once(' ')
            .filter(|(_, year)| year.len() == 4 && year.bytes().all(|c| c.is_ascii_digit()))
            .unwrap_or((&self.title, &short));
        let caption: String = caption
            .chars()
            .flat_map(char::to_uppercase)
            .take(32)
            .collect();
        let caption = Lettering::new(
            &caption,
            FontId::proportional(72.0),
            766,
            90,
            277,
            font_defs,
        );
        let letters = Lettering::new(
            mark,
            FontId::proportional(180.0),
            750,
            314,
            535,
            font_defs,
        );
        let mut rgba = Vec::with_capacity(size as usize * size as usize * 4);
        for y in 0..size {
            for x in 0..size {
                let mut color = [0u32; 3];
                let mut covered = 0;
                for sy in [1, 3] {
                    for sx in [1, 3] {
                        let u = ((4 * x + sx) * 1024 / (4 * size)) as i32;
                        let v = ((4 * y + sy) * 1024 / (4 * size)) as i32;
                        // A cartridge shell, inset from the OS icon's square.
                        let dx = (u - u.clamp(190, 834)).abs();
                        let dy = (v - v.clamp(199, 825)).abs();
                        if dx * dx + dy * dy > 158 * 158 {
                            continue;
                        }
                        let pixel = self.cartridge_pixel(u, v, &letters, &caption);
                        for (sum, channel) in color.iter_mut().zip(pixel) {
                            *sum += u32::from(channel);
                        }
                        covered += 1;
                    }
                }
                rgba.extend(color.map(|sum| (sum / covered.max(1)) as u8));
                rgba.push((covered * 255 / 4) as u8);
            }
        }
        rgba
    }

    fn cartridge_pixel(&self, x: i32, y: i32, letters: &Lettering, caption: &Lettering) -> [u8; 3] {
        // Each colorway pairs a light-reflecting shell with a dark lower lip.
        const COLORS: [([u8; 3], [u8; 3]); 8] = [
            ([30, 125, 135], [7, 49, 65]),
            ([109, 81, 156], [42, 34, 79]),
            ([186, 85, 54], [90, 39, 44]),
            ([60, 115, 169], [25, 48, 93]),
            ([144, 74, 126], [68, 36, 70]),
            ([88, 126, 79], [30, 57, 50]),
            ([178, 113, 48], [79, 53, 40]),
            ([85, 99, 124], [37, 48, 67]),
        ];
        let (light, dark) = COLORS[usize::from(self.digest[0]) % COLORS.len()];
        let mut base = mix(light, dark, ((x + y * 2) * 255 / 3072) as u8);
        if (147..168).contains(&y) && (161..863).contains(&x) {
            base = mix(base, [242, 231, 205], 152);
        }
        if (738..750).contains(&y) && (112..912).contains(&x) {
            base = mix(base, dark, 182);
        }
        // The original fn64 three-pin port mark is the small maker's stamp.
        const PORT: &[u8] = include_bytes!("../assets/fn64-app-icon.rgba");
        if (392..632).contains(&x) && (741..981).contains(&y) {
            let px = ((x - 392) * 256 / 240) as usize;
            let py = ((y - 741) * 256 / 240) as usize;
            let off = (py * 256 + px) * 4;
            let ink = port_stamp_ink([PORT[off], PORT[off + 1], PORT[off + 2], PORT[off + 3]]);
            base = mix(base, [240, 231, 209], ink);
        }
        mix(
            base,
            [255, 249, 233],
            letters.alpha_at(x, y).max(caption.alpha_at(x, y)),
        )
    }
}

/// Recover any compile-time linked app-title override via
/// `app_identity::linked_identity` so `app_identity.rs` stays the single
/// compile-time title lookup site tracked by `docs/RUNTIME-KNOBS.md`.
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
pub fn build_time_app_title() -> Option<String> {
    let mut probe_a = [0u8; 0x40];
    probe_a[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    probe_a[0x20..0x34].fill(b' ');
    let mut probe_b = probe_a;
    probe_b[0x3f] = 1;
    let a = crate::app_identity::linked_identity(&probe_a).ok()?;
    let b = crate::app_identity::linked_identity(&probe_b).ok()?;
    (a.display_title() == b.display_title()).then(|| a.display_title().to_owned())
}

fn clean_title(value: &str) -> String {
    value
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Extract port-mark stamp ink (`0..=255`) from a straight-alpha RGBA pixel of
/// `fn64-app-icon.rgba`. Premultiplying red by alpha zeroes low-alpha squircle
/// edge quantization, and the floor (`48`) sits strictly above the obsidian
/// gradient (`#191a1f..#0a0a0c`) and `#2c2f38` machined rim (`R <= 44`) while
/// rescaling the `#f7f5ef` mark (`R = 247`) smoothly across `0..=255`.
pub(crate) fn port_stamp_ink(rgba: [u8; 4]) -> u8 {
    const FLOOR: u32 = 48;
    const CEIL: u32 = 247;
    let premult_r = (u32::from(rgba[0]) * u32::from(rgba[3])) / 255;
    if premult_r <= FLOOR {
        return 0;
    }
    (((premult_r - FLOOR) * 255 + (CEIL - FLOOR) / 2) / (CEIL - FLOOR)).min(255) as u8
}

fn mix(a: [u8; 3], b: [u8; 3], weight: u8) -> [u8; 3] {
    let t = u32::from(weight);
    std::array::from_fn(|i| ((u32::from(a[i]) * (255 - t) + u32::from(b[i]) * t + 127) / 255) as u8)
}

struct Lettering {
    width: i32,
    height: i32,
    alpha: Vec<u8>,
    scale: i32,
    center_y: i32,
}

impl Lettering {
    fn new(
        text: &str,
        font: FontId,
        max_width: i32,
        max_height: i32,
        center_y: i32,
        font_defs: &FontDefinitions,
    ) -> Self {
        let options = TextOptions {
            font_hinting: false,
            ..Default::default()
        };
        let mut fonts = Fonts::new(options, font_defs.clone());
        let line =
            fonts
                .with_pixels_per_point(1.0)
                .layout_no_wrap(text.to_owned(), font, Color32::WHITE);
        let glyphs = &line.rows[0].glyphs;
        let atlas = fonts.texture_atlas().image();
        let glyph_bounds = |glyph: &egui::epaint::text::Glyph| {
            let uv = glyph.uv_rect;
            let origin = glyph.pos + uv.offset;
            (
                origin.x.round() as i32,
                origin.y.round() as i32,
                i32::from(uv.max[0] - uv.min[0]),
                i32::from(uv.max[1] - uv.min[1]),
            )
        };
        let x0 = glyphs.iter().map(|g| glyph_bounds(g).0).min().unwrap();
        let y0 = glyphs.iter().map(|g| glyph_bounds(g).1).min().unwrap();
        let width = glyphs
            .iter()
            .map(|g| {
                let (x, _, w, _) = glyph_bounds(g);
                x + w - x0
            })
            .max()
            .unwrap()
            .max(1);
        let height = glyphs
            .iter()
            .map(|g| {
                let (_, y, _, h) = glyph_bounds(g);
                y + h - y0
            })
            .max()
            .unwrap()
            .max(1);
        let mut alpha = vec![0; (width * height) as usize];
        for g in glyphs {
            let (x, y, w, h) = glyph_bounds(g);
            for row in 0..h {
                for col in 0..w {
                    let src = (
                        usize::from(g.uv_rect.min[0]) + col as usize,
                        usize::from(g.uv_rect.min[1]) + row as usize,
                    );
                    let dst = ((y - y0 + row) * width + x - x0 + col) as usize;
                    alpha[dst] = alpha[dst].max(atlas[src].a());
                }
            }
        }
        // 8-bit fixed-point scale from glyph pixels into the 1024-unit tile.
        let scale = (max_width * 256 / width).min(max_height * 256 / height);
        Self {
            width,
            height,
            alpha,
            scale,
            center_y,
        }
    }

    fn alpha_at(&self, x: i32, y: i32) -> u8 {
        let w = self.width * self.scale / 256;
        let h = self.height * self.scale / 256;
        let dx = x - (1024 - w) / 2;
        let dy = y - (self.center_y - h / 2);
        if !(0..w).contains(&dx) || !(0..h).contains(&dy) {
            return 0;
        }
        self.alpha[(dy * 256 / self.scale * self.width + dx * 256 / self.scale) as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_rom(name: &[u8]) -> Vec<u8> {
        let mut rom = vec![0; 128];
        rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        rom[0x20..0x34].fill(b' ');
        rom[0x20..0x20 + name.len()].copy_from_slice(name);
        rom
    }

    #[test]
    fn normalized_header_and_override_share_one_content_identity() {
        let rom = synthetic_rom(b"CLOUD CIRCUIT\0");
        let header = GameIdentity::from_rom(&rom).unwrap();
        assert_eq!(header.display_title(), "CLOUD CIRCUIT");
        assert_eq!(header.monogram(), "CC");
        let custom = GameIdentity::from_rom_with_title(&rom, Some("  Silver: Race/Day  ")).unwrap();
        assert_eq!(custom.display_title(), "Silver: Race/Day");
        assert_eq!(custom.bundle_name(), "Silver Race Day");
        assert_eq!(custom.monogram(), "SR");
        assert_eq!(header.id(), custom.id());
        assert_eq!(header.id(), format!("{:x}", Sha256::digest(&rom)));
        let mut modified = rom;
        modified[99] ^= 1;
        assert_ne!(header.id(), GameIdentity::from_rom(&modified).unwrap().id());
    }

    #[test]
    fn a_header_title_is_cleaned_and_a_chosen_one_is_not() {
        let rom = synthetic_rom(b"CAPTAIN_S_FOG (U)");
        let header = GameIdentity::from_rom(&rom).unwrap();
        assert_eq!(header.display_title(), "CAPTAIN'S FOG");
        let chosen = "Captain_s Fog (U) [!]";
        let custom = GameIdentity::from_rom_with_title(&rom, Some(chosen)).unwrap();
        assert_eq!(custom.display_title(), chosen);
        let baked = GameIdentity::from_manifest_title_and_sha(chosen, custom.id()).unwrap();
        assert_eq!(baked.display_title(), chosen);
    }

    #[test]
    fn rejects_noncanonical_roms_and_keeps_path_components_safe() {
        let rom = synthetic_rom(b"........");
        for magic in [[0x37, 0x80, 0x40, 0x12], [0x40, 0x12, 0x37, 0x80], [0; 4]] {
            let mut swapped = rom.clone();
            swapped[..4].copy_from_slice(&magic);
            assert!(GameIdentity::from_rom(&swapped).is_err());
        }
        assert!(GameIdentity::from_rom(&rom[..63]).is_err());
        assert!(GameIdentity::from_rom(&rom[..65]).is_err());
        let safe = GameIdentity::from_rom_with_title(&rom, Some("../ : /")).unwrap();
        assert_eq!(safe.bundle_name(), format!("N64 Game {}", &safe.id()[..8]));
        let long = GameIdentity::from_rom_with_title(&rom, Some(&"満".repeat(110))).unwrap();
        assert!(long.bundle_name().len() <= 200);
        assert!(long.bundle_name().chars().all(|c| c == '満'));
    }

    #[test]
    fn shared_icon_is_repeatable_transparent_and_title_specific() {
        let rom = synthetic_rom(b"CLOUD CIRCUIT");
        let game = GameIdentity::from_rom(&rom).unwrap();
        let same = GameIdentity::from_rom(&rom).unwrap();
        let renamed = GameIdentity::from_rom_with_title(&rom, Some("Orbit")).unwrap();
        for size in [16, 128] {
            let rgba = game.icon_rgba(size);
            assert_eq!(rgba, same.icon_rgba(size));
            assert_ne!(rgba, renamed.icon_rgba(size));
            assert_eq!(rgba.len(), (size * size * 4) as usize);
            assert_eq!(&rgba[..4], &[0; 4]);
            assert!(rgba.chunks_exact(4).any(|p| p[3] == 255 && p[0] > 220));
        }
    }

    #[test]
    fn cartridge_port_stamp_omits_obsidian_gradient_and_rim_halo() {
        let rom = synthetic_rom(b"CLOUD CIRCUIT");
        let game = GameIdentity::from_rom(&rom).unwrap();
        let rgba = game.icon_rgba(1024);
        let px = |x: usize, y: usize| -> [u8; 4] {
            let off = (y * 1024 + x) * 4;
            [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]
        };
        // Each pair shares the exact cartridge shell gradient coordinate (x + 2*y):
        // left lands on rim/gradient inside the stamp rect, right sits just outside it.
        assert_eq!(px(399, 861), px(389, 866), "left rim must not leave a halo");
        assert_eq!(px(512, 756), px(388, 818), "top obsidian gradient must not leave a halo");
        assert_eq!(px(512, 973), px(634, 912), "bottom rim must not leave a halo");
        // Port ring and center pin stamp cleanly at full maker's-mark ink.
        assert_eq!(px(512, 771), [240, 231, 209, 255]);
        assert_eq!(px(512, 861), [240, 231, 209, 255]);
    }

    #[test]
    fn manifest_identity_matches_rom_identity_without_rom_bytes() {
        let rom = synthetic_rom(b"IGNORED");
        let from_rom = GameIdentity::from_rom_with_title(&rom, Some("Baked Title 2000")).unwrap();
        let from_manifest =
            GameIdentity::from_manifest_title_and_sha("Baked Title 2000", from_rom.id()).unwrap();
        assert_eq!(from_manifest.display_title(), from_rom.display_title());
        assert_eq!(from_manifest.bundle_name(), from_rom.bundle_name());
        assert_eq!(from_manifest.id(), from_rom.id());
        assert_eq!(from_manifest.icon_rgba(64), from_rom.icon_rgba(64));
        assert!(GameIdentity::from_manifest_title_and_sha("Bad", "not-a-sha").is_err());
    }

    #[test]
    fn f8_local_cover_decoder_validates_bounds_downsamples_and_rejects_corrupt_pngs() {
        // 1. Valid small PNG decodes losslessly with deterministic content ID.
        let rgba = vec![0x44u8; 32 * 24 * 4];
        let png = fn64_render_wgpu::texture_pack::encode_rgba8_png(32, 24, &rgba).unwrap();
        let a = decode_local_cover_png_bytes(&png).unwrap();
        let b = decode_local_cover_png_bytes(&png).unwrap();
        assert_eq!(a, b);
        assert_eq!((a.width, a.height), (32, 24));
        assert_ne!(a.id, 0);

        // 2. Oversized-but-valid local PNG (>256px) downsamples cleanly while preserving aspect.
        let big_rgba = vec![0xAAu8; 512 * 256 * 4];
        let big_png = fn64_render_wgpu::texture_pack::encode_rgba8_png(512, 256, &big_rgba).unwrap();
        let scaled = decode_local_cover_png_bytes(&big_png).unwrap();
        assert_eq!((scaled.width, scaled.height), (256, 128));
        assert_eq!(scaled.rgba.len(), 256 * 128 * 4);

        // 3. Corrupt bytes and missing files fail loudly so callers fall back to procedural art.
        assert!(decode_local_cover_png_bytes(b"not a png").is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(decode_local_cover_png(&dir.path().join("absent.png")).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn japanese_titles_render_distinct_non_tofu_icons() {
        let rom = synthetic_rom(b"JP ICON");
        let hiragana = GameIdentity::from_rom_with_title(
            &rom,
            Some("\u{3042}\u{3044}\u{3046}\u{3048}"),
        )
        .unwrap();
        let katakana = GameIdentity::from_rom_with_title(
            &rom,
            Some("\u{30A2}\u{30A4}\u{30A6}\u{30A8}"),
        )
        .unwrap();
        let kanji = GameIdentity::from_rom_with_title(
            &rom,
            Some("\u{65E5}\u{672C}\u{5927}\u{5C71}"),
        )
        .unwrap();
        let replacement = GameIdentity::from_rom_with_title(
            &rom,
            Some("\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}"),
        )
        .unwrap();

        let h_px = hiragana.icon_rgba(64);
        let k_px = katakana.icon_rgba(64);
        let c_px = kanji.icon_rgba(64);
        let r_px = replacement.icon_rgba(64);

        assert_ne!(h_px, k_px);
        assert_ne!(h_px, c_px);
        assert_ne!(k_px, c_px);
        assert_ne!(h_px, r_px);
        assert_ne!(k_px, r_px);
        assert_ne!(c_px, r_px);
    }

    #[test]
    fn latin_icon_rgba_matches_default_font_definitions_byte_for_byte() {
        let rom = synthetic_rom(b"CLOUD CIRCUIT");
        let game = GameIdentity::from_rom(&rom).unwrap();
        let bare_default = FontDefinitions::default();
        for size in [16, 64, 128] {
            assert_eq!(
                game.icon_rgba(size),
                game.icon_rgba_with_fonts(size, &bare_default),
                "Latin icon_rgba({size}) must remain byte-identical to FontDefinitions::default()"
            );
        }
    }

    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    fn knobs_from_argv(argv: &[std::ffi::OsString]) -> crate::cli::Knobs {
        use clap::Parser as _;

        let cli = crate::cli::Cli::try_parse_from(argv).expect("valid launch argv");
        let file = crate::cli::load_file_config_with_profile(
            cli.config.as_deref(),
            cli.profile_dir.as_deref(),
            cli.shard_root.as_deref(),
        );
        crate::cli::Knobs::resolve(cli, file, |_| None)
    }

    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    #[test]
    fn curated_homebrew_title_overrides_stale_rom_header_on_launch_relaunch_and_switch() {
        let profile = tempfile::tempdir().unwrap();
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(profile.path()));
        std::fs::create_dir_all(paths.roms_dir()).unwrap();

        // Stale header literally contains "SpellCraft          " while installed
        // from the Free Games catalog as "Junkrunner 64".
        let junkrunner_bytes = synthetic_rom(b"SpellCraft          ");
        let junkrunner_path = paths.roms_dir().join("Junkrunner 64.z64");
        std::fs::write(&junkrunner_path, &junkrunner_bytes).unwrap();
        let junkrunner_sha = format!("{:x}", Sha256::digest(&junkrunner_bytes));

        let retail_bytes = synthetic_rom(b"STAR RACER          ");
        let retail_dir = profile.path().join("private-host-folder");
        std::fs::create_dir_all(&retail_dir).unwrap();
        let retail_path = retail_dir.join("unrelated_filename.z64");
        std::fs::write(&retail_path, &retail_bytes).unwrap();

        // Without homebrew metadata, GameIdentity falls back to the ROM header.
        assert_eq!(
            GameIdentity::from_rom(&junkrunner_bytes)
                .unwrap()
                .display_title(),
            "SpellCraft"
        );

        crate::rom_shelf::record_indexed_homebrew(
            &paths,
            &junkrunner_path,
            &junkrunner_sha,
            "Junkrunner 64",
            "Action",
        )
        .unwrap();

        let shelf = crate::rom_shelf::discover(&paths);
        let shelf_entry = shelf
            .iter()
            .find(|rom| rom.path == junkrunner_path)
            .expect("installed homebrew on shelf");
        assert_eq!(shelf_entry.title, "Junkrunner 64");

        // 1. Initial launch from Home shelf.
        let base_home_argv: Vec<std::ffi::OsString> = vec![
            "fn64".into(),
            "--profile-dir".into(),
            profile.path().as_os_str().to_os_string(),
        ];
        let home_launch_argv = crate::relaunch::build_unpatched_home_argv(
            &base_home_argv,
            &junkrunner_path,
            crate::relaunch::StartedBy::Player,
            true,
        );
        let home_knobs = knobs_from_argv(&home_launch_argv);
        let launched = GameIdentity::for_launch(
            &junkrunner_bytes,
            None,
            &home_knobs,
            &home_knobs.profile_paths(),
        )
        .unwrap();
        assert_eq!(launched.display_title(), "Junkrunner 64");
        assert_eq!(launched.id(), junkrunner_sha);
        assert_eq!(
            launched.icon_rgba(32),
            GameIdentity::from_rom_with_title(&junkrunner_bytes, Some("Junkrunner 64"))
                .unwrap()
                .icon_rgba(32)
        );

        // 2. Direct CLI launch (`fn64 --profile-dir <dir> --rom <path>`).
        let cli_argv: Vec<std::ffi::OsString> = vec![
            "fn64".into(),
            "--profile-dir".into(),
            profile.path().as_os_str().to_os_string(),
            "--rom".into(),
            junkrunner_path.as_os_str().to_os_string(),
        ];
        let cli_knobs = knobs_from_argv(&cli_argv);
        let cli_launched = GameIdentity::for_launch(
            &junkrunner_bytes,
            None,
            &cli_knobs,
            &cli_knobs.profile_paths(),
        )
        .unwrap();
        assert_eq!(cli_launched.display_title(), "Junkrunner 64");

        // 3. Same-game relaunch (e.g. requires_restart setting or native exec).
        let relaunch_argv = crate::relaunch::build_relaunch_argv(&home_launch_argv, None);
        let relaunch_knobs = knobs_from_argv(&relaunch_argv);
        let relaunched = GameIdentity::for_launch(
            &junkrunner_bytes,
            None,
            &relaunch_knobs,
            &relaunch_knobs.profile_paths(),
        )
        .unwrap();
        assert_eq!(relaunched.display_title(), "Junkrunner 64");

        // 4. Game switch: Junkrunner -> retail ROM never leaks Junkrunner's title
        //    or host path; switching back -> Junkrunner restores "Junkrunner 64".
        let switched_to_retail_argv = crate::relaunch::build_unpatched_home_argv(
            &home_launch_argv,
            &retail_path,
            crate::relaunch::StartedBy::Player,
            true,
        );
        let retail_knobs = knobs_from_argv(&switched_to_retail_argv);
        let retail_identity = GameIdentity::for_launch(
            &retail_bytes,
            None,
            &retail_knobs,
            &retail_knobs.profile_paths(),
        )
        .unwrap();
        assert_eq!(retail_identity.display_title(), "STAR RACER");
        assert!(!retail_identity
            .display_title()
            .contains("private-host-folder"));
        assert!(!retail_identity.display_title().contains("unrelated"));

        let switched_back_argv = crate::relaunch::build_unpatched_home_argv(
            &switched_to_retail_argv,
            &junkrunner_path,
            crate::relaunch::StartedBy::Player,
            true,
        );
        let back_knobs = knobs_from_argv(&switched_back_argv);
        let back_identity = GameIdentity::for_launch(
            &junkrunner_bytes,
            None,
            &back_knobs,
            &back_knobs.profile_paths(),
        )
        .unwrap();
        assert_eq!(back_identity.display_title(), "Junkrunner 64");

        // 5. Secondary player profile resolves the shared household homebrew title.
        let player2 = paths.player(&profile.path().join("profiles/player-0123456789abcdef"));
        let p2_identity = GameIdentity::for_launch(
            &junkrunner_bytes,
            None,
            &crate::cli::Knobs::default(),
            &player2,
        )
        .unwrap();
        assert_eq!(p2_identity.display_title(), "Junkrunner 64");
    }

    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    #[test]
    fn launch_title_precedence_respects_explicit_override_fn64_toml_manifest_homebrew_and_header() {
        let profile = tempfile::tempdir().unwrap();
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(profile.path()));
        std::fs::create_dir_all(paths.roms_dir()).unwrap();

        let rom = synthetic_rom(b"SpellCraft          ");
        let rom_path = paths.roms_dir().join("Junkrunner 64.z64");
        std::fs::write(&rom_path, &rom).unwrap();
        let sha = format!("{:x}", Sha256::digest(&rom));

        let empty_knobs = crate::cli::Knobs::default();

        // Precedence 5: no curated metadata -> cleaned ROM header.
        let base = GameIdentity::for_launch(&rom, None, &empty_knobs, &paths).unwrap();
        assert_eq!(base.display_title(), "SpellCraft");

        // Precedence 4: installed homebrew metadata beats stale ROM header.
        crate::rom_shelf::record_indexed_homebrew(
            &paths,
            &rom_path,
            &sha,
            "Junkrunner 64",
            "Action",
        )
        .unwrap();
        let hb = GameIdentity::for_launch(&rom, None, &empty_knobs, &paths).unwrap();
        assert_eq!(hb.display_title(), "Junkrunner 64");

        // Precedence 3: exact-SHA256 art-manifest.json beats homebrew metadata.
        let cache_dir = paths.roms_dir().with_file_name("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let manifest = serde_json::json!({
            "version": 1,
            "entries": [
                {
                    "sha256": sha,
                    "title": "Junkrunner 64 Manifest",
                    "boxart_url": "https://example.invalid/jr.png"
                },
                {
                    "sha256": "ff".repeat(32),
                    "title": "Wrong Game",
                    "boxart_url": "https://example.invalid/other.png"
                }
            ]
        });
        std::fs::write(cache_dir.join("art-manifest.json"), manifest.to_string()).unwrap();
        let art = GameIdentity::for_launch(&rom, None, &empty_knobs, &paths).unwrap();
        assert_eq!(art.display_title(), "Junkrunner 64 Manifest");

        // Precedence 2b: profile fn64.toml [game.<sha256>] title beats art manifest.
        crate::video_config::save_game_title(paths.config_dir(), &sha, Some("Profile Renamed"))
            .unwrap();
        let prof_toml = GameIdentity::for_launch(&rom, None, &empty_knobs, &paths).unwrap();
        assert_eq!(prof_toml.display_title(), "Profile Renamed");

        // Precedence 2a: external --config fn64.toml override beats profile fn64.toml.
        let ext_cfg = profile.path().join("external.toml");
        std::fs::write(
            &ext_cfg,
            format!("[game.{sha}]\ntitle = \"External Config Title\"\n"),
        )
        .unwrap();
        let ext_argv: Vec<std::ffi::OsString> = vec![
            "fn64".into(),
            "--profile-dir".into(),
            profile.path().as_os_str().to_os_string(),
            "--config".into(),
            ext_cfg.as_os_str().to_os_string(),
            "--rom".into(),
            rom_path.as_os_str().to_os_string(),
        ];
        let ext_knobs = knobs_from_argv(&ext_argv);
        let ext = GameIdentity::for_launch(&rom, None, &ext_knobs, &paths).unwrap();
        assert_eq!(ext.display_title(), "External Config Title");

        // Precedence 1: explicit app-title override wins over every config/catalog tier.
        let explicit =
            GameIdentity::for_launch(&rom, Some("Explicit App Title"), &ext_knobs, &paths)
                .unwrap();
        assert_eq!(explicit.display_title(), "Explicit App Title");
        assert_eq!(explicit.id(), sha);

        // Retail ROM with no curated metadata keeps cleaned cartridge header.
        let retail = synthetic_rom(b"CAPTAIN_S_FOG (U)   ");
        let retail_id = GameIdentity::for_launch(&retail, None, &ext_knobs, &paths).unwrap();
        assert_eq!(retail_id.display_title(), "CAPTAIN'S FOG");
    }
}

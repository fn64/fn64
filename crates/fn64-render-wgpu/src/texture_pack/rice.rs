//! Clean-room Rice / GlideN64 filename grammar parser and paired `_rgb` + `_a`
//! RGBA8 merger for RT64 `rt64.json` `autoPath: "rice"` packs.
//!
//! ## Clean-room provenance
//! - Filename grammar: public community Rice / GlideN64 naming convention
//!   `<INTERNAL_NAME>#<CRC>#<FMT>#<SIZ>[#<PAL_CRC>][_all|_ciByRGBA|_rgb|_a].{png,dds}`
//!   and MIT RT64 `TEXTURE-PACKS.md` `hashes.rice` join keys.
//! - Clean-room policy: fn64 does NOT compute a standalone GPL Rice runtime
//!   texture hash. Rice-named assets are joined strictly through MIT RT64
//!   `rt64.json` `hashes.rice` -> `hashes.rt64` v5 mappings.
//!
//! Strictly `Presentation`-scoped: never writes guest RDRAM, never alters CPU
//! rasterizers, and never perturbs `SimulationStateDigest`.

use std::fmt;

use super::{DecodedTexture, TextureOverrideFormat, TexturePackError};

/// Normalized opaque Rice / GlideN64 identifier tuple used as a join key
/// between `rt64.json` `hashes.rice` and Rice-named texture files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RiceTextureKey {
    pub tex_crc: u32,
    pub fmt: u8,
    pub siz: u8,
    pub pal_crc: Option<u32>,
}

impl RiceTextureKey {
    /// Canonical lowercase representation `<8hex>#<fmt>#<siz>[#<8hex>]`.
    pub fn canonical_string(self) -> String {
        match self.pal_crc {
            Some(pal) => format!("{:08x}#{}#{}#{:08x}", self.tex_crc, self.fmt, self.siz, pal),
            None => format!("{:08x}#{}#{}", self.tex_crc, self.fmt, self.siz),
        }
    }

    /// Return the palette-less variant of this key (used to match `_ciByRGBA`
    /// or bare CI filenames when no palette-specific file exists).
    pub const fn without_palette(self) -> Self {
        Self {
            pal_crc: None,
            ..self
        }
    }
}

impl fmt::Display for RiceTextureKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_string())
    }
}

/// Suffix variant of a Rice-named texture filename inside an RT64 pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RiceImageVariant {
    /// `_all.{png,dds}` - combined RGBA image.
    All,
    /// `_ciByRGBA.{png,dds}` or `_allciByRGBA.{png,dds}` - full RGBA replacement
    /// for a color-indexed tile.
    CiByRgba,
    /// No suffix (`<NAME>#<CRC>#<FMT>#<SIZ>[#<PAL_CRC>].{png,dds}`).
    Bare,
    /// `_rgb.{png,dds}` - RGB channels (optionally paired with `_a`).
    Rgb,
    /// `_a.{png,dds}` - grayscale alpha plane (optionally paired with `_rgb`).
    Alpha,
}

/// Parsed Rice filename metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRiceTextureName {
    pub internal_name: String,
    pub key: RiceTextureKey,
    pub variant: RiceImageVariant,
    pub format: TextureOverrideFormat,
}

fn parse_hex_u32_exact8(token: &str) -> Option<u32> {
    if token.len() != 8 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(token, 16).ok()
}

fn parse_single_digit_max(token: &str, max: u8) -> Option<u8> {
    if token.len() != 1 {
        return None;
    }
    let b = token.as_bytes()[0];
    if !b.is_ascii_digit() {
        return None;
    }
    let v = b - b'0';
    (v <= max).then_some(v)
}

/// Parse the database / `rt64.json` Rice identifier `<8hex>#<fmt>#<siz>[#<8hex>]`.
pub fn parse_rice_database_key(raw: &str) -> Result<RiceTextureKey, TexturePackError> {
    let parts: Vec<&str> = raw.split('#').collect();
    if parts.len() != 3 && parts.len() != 4 {
        return Err(TexturePackError::RiceCodec(format!(
            "invalid Rice key {raw:?}: expected 3 or 4 '#'-separated fields"
        )));
    }
    let tex_crc = parse_hex_u32_exact8(parts[0]).ok_or_else(|| {
        TexturePackError::RiceCodec(format!(
            "invalid Rice texture CRC {:?} (expected 8 hex digits)",
            parts[0]
        ))
    })?;
    let fmt = parse_single_digit_max(parts[1], 4).ok_or_else(|| {
        TexturePackError::RiceCodec(format!(
            "invalid Rice format {:?} (expected 0..=4)",
            parts[1]
        ))
    })?;
    let siz = parse_single_digit_max(parts[2], 3).ok_or_else(|| {
        TexturePackError::RiceCodec(format!(
            "invalid Rice pixel size {:?} (expected 0..=3)",
            parts[2]
        ))
    })?;
    let pal_crc = if parts.len() == 4 {
        Some(parse_hex_u32_exact8(parts[3]).ok_or_else(|| {
            TexturePackError::RiceCodec(format!(
                "invalid Rice palette CRC {:?} (expected 8 hex digits)",
                parts[3]
            ))
        })?)
    } else {
        None
    };
    Ok(RiceTextureKey {
        tex_crc,
        fmt,
        siz,
        pal_crc,
    })
}

/// Parse a Rice-named texture filename:
/// `<INTERNAL_NAME>#<CRC>#<FMT>#<SIZ>[#<PAL_CRC>][_all|_ciByRGBA|_allciByRGBA|_rgb|_a].{png,dds}`.
///
/// Returns `None` if the filename does not match the Rice naming grammar.
pub fn parse_rice_texture_filename(file_name: &str) -> Option<ParsedRiceTextureName> {
    let (stem, ext) = file_name.rsplit_once('.')?;
    let format = if ext.eq_ignore_ascii_case("png") {
        TextureOverrideFormat::Png
    } else if ext.eq_ignore_ascii_case("dds") {
        TextureOverrideFormat::Dds
    } else {
        return None;
    };

    let stem_lower = stem.to_ascii_lowercase();
    let (base, variant) = if stem_lower.ends_with("_allcibyrgba") {
        (
            &stem[..stem.len() - "_allcibyrgba".len()],
            RiceImageVariant::CiByRgba,
        )
    } else if stem_lower.ends_with("_cibyrgba") {
        (
            &stem[..stem.len() - "_cibyrgba".len()],
            RiceImageVariant::CiByRgba,
        )
    } else if stem_lower.ends_with("_all") {
        (&stem[..stem.len() - "_all".len()], RiceImageVariant::All)
    } else if stem_lower.ends_with("_rgb") {
        (&stem[..stem.len() - "_rgb".len()], RiceImageVariant::Rgb)
    } else if stem_lower.ends_with("_a") {
        (&stem[..stem.len() - "_a".len()], RiceImageVariant::Alpha)
    } else {
        (stem, RiceImageVariant::Bare)
    };

    let parts: Vec<&str> = base.split('#').collect();
    if parts.len() < 4 {
        return None;
    }

    if parts.len() >= 5 {
        let n = parts.len();
        if let (Some(tex_crc), Some(fmt), Some(siz), Some(pal_crc)) = (
            parse_hex_u32_exact8(parts[n - 4]),
            parse_single_digit_max(parts[n - 3], 4),
            parse_single_digit_max(parts[n - 2], 3),
            parse_hex_u32_exact8(parts[n - 1]),
        ) {
            let internal_name = parts[..n - 4].join("#");
            if !internal_name.is_empty() {
                return Some(ParsedRiceTextureName {
                    internal_name,
                    key: RiceTextureKey {
                        tex_crc,
                        fmt,
                        siz,
                        pal_crc: Some(pal_crc),
                    },
                    variant,
                    format,
                });
            }
        }
    }

    let n = parts.len();
    let tex_crc = parse_hex_u32_exact8(parts[n - 3])?;
    let fmt = parse_single_digit_max(parts[n - 2], 4)?;
    let siz = parse_single_digit_max(parts[n - 1], 3)?;
    let internal_name = parts[..n - 3].join("#");
    if internal_name.is_empty() {
        return None;
    }
    Some(ParsedRiceTextureName {
        internal_name,
        key: RiceTextureKey {
            tex_crc,
            fmt,
            siz,
            pal_crc: None,
        },
        variant,
        format,
    })
}

/// Merge a paired Rice `_rgb` image and `_a` alpha-plane image into a single
/// RGBA8888 [`DecodedTexture`].
///
/// RGB channels come directly from `rgb`; alpha comes from the Rec.601 luma of
/// `alpha`'s RGB channels (identical to `r` whenever `alpha` is grayscale).
pub fn merge_rice_rgb_and_alpha(
    rgb: DecodedTexture,
    alpha: DecodedTexture,
) -> Result<DecodedTexture, TexturePackError> {
    if rgb.width() != alpha.width() || rgb.height() != alpha.height() {
        return Err(TexturePackError::RiceCodec(format!(
            "paired _rgb ({}x{}) and _a ({}x{}) dimensions do not match",
            rgb.width(),
            rgb.height(),
            alpha.width(),
            alpha.height()
        )));
    }
    let width = rgb.width();
    let height = rgb.height();
    let rgb_px = rgb.rgba8();
    let alpha_px = alpha.rgba8();
    let mut out = Vec::with_capacity(rgb_px.len());
    for (c, a) in rgb_px.chunks_exact(4).zip(alpha_px.chunks_exact(4)) {
        let luma = ((u16::from(a[0]) * 77 + u16::from(a[1]) * 150 + u16::from(a[2]) * 29 + 128)
            >> 8) as u8;
        out.extend_from_slice(&[c[0], c[1], c[2], luma]);
    }
    DecodedTexture::try_new(width, height, out)
}

/// Convert an unpaired `_rgb` Rice image to opaque RGBA8 (`alpha = 255`).
pub fn rice_rgb_only_to_rgba(rgb: DecodedTexture) -> DecodedTexture {
    let width = rgb.width();
    let height = rgb.height();
    let mut out = rgb.rgba8().to_vec();
    for px in out.chunks_exact_mut(4) {
        px[3] = 255;
    }
    DecodedTexture::try_new(width, height, out).expect("dimensions unchanged")
}

/// Convert an unpaired `_a` Rice image to white RGBA8 with luma in alpha.
pub fn rice_alpha_only_to_rgba(alpha: DecodedTexture) -> DecodedTexture {
    let width = alpha.width();
    let height = alpha.height();
    let mut out = Vec::with_capacity(alpha.rgba8().len());
    for a in alpha.rgba8().chunks_exact(4) {
        let luma = ((u16::from(a[0]) * 77 + u16::from(a[1]) * 150 + u16::from(a[2]) * 29 + 128)
            >> 8) as u8;
        out.extend_from_slice(&[255, 255, 255, luma]);
    }
    DecodedTexture::try_new(width, height, out).expect("dimensions unchanged")
}

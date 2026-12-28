//! Narrow Rice PNG suffix grammar and RT64 database Rice identifier parser.
//!
//! Grammar (M3.1):
//! - Filename form: `<label>#<8hex>#<fmt>#<siz>[#<8hex>]_all.png`
//!   - Full match, nonempty `<label>` without `#` (never a game selector)
//!   - `<8hex>`: exact 8 ASCII hex digits (normalized lowercase, leading zeros preserved)
//!   - `<fmt>`: integer `0..=4`
//!   - `<siz>`: integer `0..=3`
//!   - optional `[#<8hex>]` palette CRC token
//! - Database form (inside `rt64.json` `hashes.rice`):
//!   `<8hex>#<fmt>#<siz>[#<8hex>]` (omits `<label>`, initial `#`, and `_all.png`)
//!
//! Separate alpha planes (`_a.png`, `_rgb.png`), CI-specific suffixes
//! (`_ciByRGBA.png`, `_allciByRGBA.png`), and undocumented suffixes are
//! explicitly classified as unsupported. No standalone Rice hash is computed.

/// Normalized opaque Rice texture identifier tuple.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RiceId {
    pub tex_crc: String,
    pub fmt: u8,
    pub siz: u8,
    pub pal_crc: Option<String>,
}

impl RiceId {
    /// Canonical lowercase database form `<8hex>#<fmt>#<siz>[#<8hex>]`.
    pub fn canonical_string(&self) -> String {
        match &self.pal_crc {
            Some(pal) => format!("{}#{}#{}#{pal}", self.tex_crc, self.fmt, self.siz),
            None => format!("{}#{}#{}", self.tex_crc, self.fmt, self.siz),
        }
    }

    /// True if `fmt == 2` (CI color-index format) and no palette token is present.
    pub const fn is_ci_missing_palette(&self) -> bool {
        self.fmt == 2 && self.pal_crc.is_none()
    }
}

/// Parsed Rice PNG filename separating the opaque label from the Rice tuple.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRiceFilename {
    pub label: String,
    pub id: RiceId,
}

/// Typed refusal for Rice identifier/filename parsing.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RiceParseError {
    #[error("unsupported Rice texture variant: {detail}")]
    UnsupportedVariant { detail: String },
    #[error("invalid Rice identifier grammar: {detail}")]
    InvalidGrammar { detail: String },
}

fn normalize_hex8(token: &str) -> Option<String> {
    if token.len() != 8 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(token.to_ascii_lowercase())
}

fn parse_single_digit_range(token: &str, max: u8) -> Option<u8> {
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

/// Parse the RT64 database form `<8hex>#<fmt>#<siz>[#<8hex>]`.
pub fn parse_rice_database_id(raw: &str) -> Result<RiceId, RiceParseError> {
    let parts: Vec<&str> = raw.split('#').collect();
    if parts.len() != 3 && parts.len() != 4 {
        return Err(RiceParseError::InvalidGrammar {
            detail: format!("expected 3 or 4 '#'-separated tokens, got {}", parts.len()),
        });
    }
    let tex_crc = normalize_hex8(parts[0]).ok_or_else(|| RiceParseError::InvalidGrammar {
        detail: format!("texture CRC token {:?} is not 8 hex digits", parts[0]),
    })?;
    let fmt = parse_single_digit_range(parts[1], 4).ok_or_else(|| {
        RiceParseError::InvalidGrammar {
            detail: format!("fmt token {:?} outside 0..=4", parts[1]),
        }
    })?;
    let siz = parse_single_digit_range(parts[2], 3).ok_or_else(|| {
        RiceParseError::InvalidGrammar {
            detail: format!("siz token {:?} outside 0..=3", parts[2]),
        }
    })?;
    let pal_crc = if parts.len() == 4 {
        Some(
            normalize_hex8(parts[3]).ok_or_else(|| RiceParseError::InvalidGrammar {
                detail: format!("palette CRC token {:?} is not 8 hex digits", parts[3]),
            })?,
        )
    } else {
        None
    };
    Ok(RiceId {
        tex_crc,
        fmt,
        siz,
        pal_crc,
    })
}

/// Parse a Rice PNG filename matching `<label>#<8hex>#<fmt>#<siz>[#<8hex>]_all.png`.
pub fn parse_rice_png_filename(file_name: &str) -> Result<ParsedRiceFilename, RiceParseError> {
    let lower = file_name.to_ascii_lowercase();
    for unsupported in [
        "_a.png",
        "_rgb.png",
        "_cibyrgba.png",
        "_allcibyrgba.png",
    ] {
        if lower.ends_with(unsupported) {
            return Err(RiceParseError::UnsupportedVariant {
                detail: format!("separate alpha / CI-by-RGBA suffix {unsupported} is unsupported"),
            });
        }
    }

    let Some(stem_before_all) = file_name.strip_suffix("_all.png") else {
        if lower.ends_with("_all.png") {
            return Err(RiceParseError::InvalidGrammar {
                detail: "Rice filename suffix must be lowercase '_all.png'".into(),
            });
        }
        return Err(RiceParseError::UnsupportedVariant {
            detail: "filename does not end with '_all.png'".into(),
        });
    };

    let Some((label, rest)) = stem_before_all.split_once('#') else {
        return Err(RiceParseError::InvalidGrammar {
            detail: "missing '#' separating label from Rice tuple".into(),
        });
    };
    if label.is_empty() {
        return Err(RiceParseError::InvalidGrammar {
            detail: "empty label before first '#'".into(),
        });
    }
    let id = parse_rice_database_id(rest)?;
    Ok(ParsedRiceFilename {
        label: label.to_owned(),
        id,
    })
}

/// True if a filename appears to be attempting a Rice `#`-delimited naming
/// scheme (used to distinguish Rice candidates from ordinary native filenames).
pub fn looks_like_rice_png(file_name: &str) -> bool {
    file_name.contains('#') && file_name.to_ascii_lowercase().ends_with(".png")
}

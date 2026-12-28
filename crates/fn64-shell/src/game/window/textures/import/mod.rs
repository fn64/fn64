//! Evidence-backed M3 texture pack importer and read-only `.nrm` inspector.
//!
//! Zero guesswork: every converted replacement is backed by either a live
//! session-local tile observation for the active ROM `D` (admitted MIT RT64 v5
//! or locally verified Rice observation), an explicit user-paired fn64 dump
//! verified against `D`'s observations, or a native F1 `<K>.png` filename.
//! Never hashes replacement pixels to guess originals, never extracts `.nrm`
//! archives to disk, and never executes or activates code payloads.

pub mod nrm;
pub mod proof;
pub mod rice;
pub mod rt64;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use fn64_render_wgpu::texture_pack::DecodedTexture;
use sha2::{Digest, Sha256};

/// Maximum files scanned during a single M3 import preview.
pub const MAX_IMPORT_FILES: usize = 4_096;
/// Maximum aggregate raw input bytes scanned during a single preview (256 MiB).
pub const MAX_IMPORT_INPUT_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum `rt64.json` size (2 MiB).
pub const MAX_MAPPING_JSON_BYTES: usize = 2 * 1024 * 1024;
/// Maximum `rt64.json` mapping rows.
pub const MAX_MAPPING_ROWS: usize = 16_384;
/// Maximum directory/JSON nesting depth.
pub const MAX_IMPORT_DEPTH: usize = 16;
/// Maximum aggregate expanded RGBA8 pixel bytes including mipmaps (512 MiB).
pub const MAX_AGGREGATE_EXPANDED_PIXEL_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum displayed diagnostic examples in preview UI (totals remain exact).
pub const MAX_DISPLAYED_PREVIEW_ROWS: usize = 128;

/// Compute SHA-256 of `bytes` as raw 32 bytes.
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Format a 32-byte digest as 64 lowercase ASCII hex digits.
pub fn hex_encode_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Preflight PNG structure before pixel decompression, rejecting trailing bytes
/// after `IEND`.
pub fn preflight_png_strict(bytes: &[u8]) -> Result<(u32, u32, u64), String> {
    fn64_render_wgpu::texture_pack::preflight_png_strict(bytes).map_err(|e| e.to_string())
}

/// Strictly validate (no trailing bytes after `IEND`) and decode a PNG image.
pub fn decode_png_strict(bytes: &[u8]) -> Result<DecodedTexture, String> {
    fn64_render_wgpu::texture_pack::decode_png_strict(bytes).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Strict bounded RFC 8259 JSON parser (rejects duplicate keys, depth, nodes,
// and oversized strings deterministically).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct StrictJsonLimits {
    pub max_bytes: usize,
    pub max_depth: usize,
    pub max_nodes: usize,
    pub max_string_bytes: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum StrictJsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Array(Vec<StrictJsonValue>),
    Object(BTreeMap<String, StrictJsonValue>),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StrictJsonError {
    #[error("JSON input exceeds {limit}-byte limit ({actual} bytes)")]
    TooLarge { actual: usize, limit: usize },
    #[error("JSON input is not valid UTF-8")]
    InvalidUtf8,
    #[error("JSON nesting depth exceeds limit {limit}")]
    DepthExceeded { limit: usize },
    #[error("JSON node count exceeds limit {limit}")]
    NodeCountExceeded { limit: usize },
    #[error("JSON string length exceeds {limit}-byte limit")]
    StringTooLong { limit: usize },
    #[error("duplicate JSON object key {key:?}")]
    DuplicateKey { key: String },
    #[error("malformed JSON at byte {offset}: {detail}")]
    Syntax { offset: usize, detail: String },
}

pub fn parse_strict_json(
    bytes: &[u8],
    limits: StrictJsonLimits,
) -> Result<StrictJsonValue, StrictJsonError> {
    if bytes.len() > limits.max_bytes {
        return Err(StrictJsonError::TooLarge {
            actual: bytes.len(),
            limit: limits.max_bytes,
        });
    }
    let text = std::str::from_utf8(bytes).map_err(|_| StrictJsonError::InvalidUtf8)?;
    let mut parser = JsonParser {
        text,
        src: text.as_bytes(),
        pos: 0,
        limits,
        nodes: 0,
    };
    parser.skip_ws();
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.src.len() {
        return Err(StrictJsonError::Syntax {
            offset: parser.pos,
            detail: "trailing tokens after root JSON value".into(),
        });
    }
    Ok(val)
}

struct JsonParser<'a> {
    text: &'a str,
    src: &'a [u8],
    pos: usize,
    limits: StrictJsonLimits,
    nodes: usize,
}

impl<'a> JsonParser<'a> {
    fn bump_node(&mut self) -> Result<(), StrictJsonError> {
        self.nodes += 1;
        if self.nodes > self.limits.max_nodes {
            return Err(StrictJsonError::NodeCountExceeded {
                limit: self.limits.max_nodes,
            });
        }
        Ok(())
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.src.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<StrictJsonValue, StrictJsonError> {
        self.bump_node()?;
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(StrictJsonError::Syntax {
                offset: self.pos,
                detail: "unexpected end of JSON input".into(),
            });
        };
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(StrictJsonValue::String),
            b't' => self.expect_literal(b"true", StrictJsonValue::Bool(true)),
            b'f' => self.expect_literal(b"false", StrictJsonValue::Bool(false)),
            b'n' => self.expect_literal(b"null", StrictJsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(StrictJsonError::Syntax {
                offset: self.pos,
                detail: format!("unexpected byte {b:#04x}"),
            }),
        }
    }

    fn expect_literal(
        &mut self,
        lit: &[u8],
        value: StrictJsonValue,
    ) -> Result<StrictJsonValue, StrictJsonError> {
        if self.src.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(value)
        } else {
            Err(StrictJsonError::Syntax {
                offset: self.pos,
                detail: "invalid JSON literal".into(),
            })
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<StrictJsonValue, StrictJsonError> {
        if depth > self.limits.max_depth {
            return Err(StrictJsonError::DepthExceeded {
                limit: self.limits.max_depth,
            });
        }
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(StrictJsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(StrictJsonError::Syntax {
                    offset: self.pos,
                    detail: "expected object key string".into(),
                });
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(StrictJsonError::Syntax {
                    offset: self.pos,
                    detail: "expected ':' after object key".into(),
                });
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            if map.contains_key(&key) {
                return Err(StrictJsonError::DuplicateKey { key });
            }
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(StrictJsonValue::Object(map));
                }
                _ => {
                    return Err(StrictJsonError::Syntax {
                        offset: self.pos,
                        detail: "expected ',' or '}' in object".into(),
                    });
                }
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<StrictJsonValue, StrictJsonError> {
        if depth > self.limits.max_depth {
            return Err(StrictJsonError::DepthExceeded {
                limit: self.limits.max_depth,
            });
        }
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(StrictJsonValue::Array(items));
        }
        loop {
            let val = self.parse_value(depth)?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(StrictJsonValue::Array(items));
                }
                _ => {
                    return Err(StrictJsonError::Syntax {
                        offset: self.pos,
                        detail: "expected ',' or ']' in array".into(),
                    });
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, StrictJsonError> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err(StrictJsonError::Syntax {
                    offset: self.pos,
                    detail: "unescaped control character in JSON string".into(),
                });
            }
            if b == b'\\' {
                self.pos += 1;
                let Some(&esc) = self.src.get(self.pos) else {
                    return Err(StrictJsonError::Syntax {
                        offset: self.pos,
                        detail: "unterminated escape in JSON string".into(),
                    });
                };
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        let ch = if (0xD800..=0xDBFF).contains(&code) {
                            if self.src.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err(StrictJsonError::Syntax {
                                    offset: self.pos,
                                    detail: "unpaired high UTF-16 surrogate".into(),
                                });
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(StrictJsonError::Syntax {
                                    offset: self.pos,
                                    detail: "invalid low UTF-16 surrogate".into(),
                                });
                            }
                            let combined = 0x10000
                                + ((u32::from(code) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00);
                            char::from_u32(combined).ok_or_else(|| StrictJsonError::Syntax {
                                offset: self.pos,
                                detail: "invalid Unicode scalar value".into(),
                            })?
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err(StrictJsonError::Syntax {
                                offset: self.pos,
                                detail: "unpaired low UTF-16 surrogate".into(),
                            });
                        } else {
                            char::from_u32(u32::from(code)).ok_or_else(|| {
                                StrictJsonError::Syntax {
                                    offset: self.pos,
                                    detail: "invalid Unicode escape".into(),
                                }
                            })?
                        };
                        out.push(ch);
                    }
                    _ => {
                        return Err(StrictJsonError::Syntax {
                            offset: self.pos,
                            detail: "invalid JSON escape sequence".into(),
                        });
                    }
                }
            } else {
                // O(1) per byte: scan a contiguous unescaped span from the
                // already UTF-8-validated `self.text` without re-validating.
                let span_start = self.pos;
                while self.pos < self.src.len() {
                    let ch_byte = self.src[self.pos];
                    if ch_byte == b'"' || ch_byte == b'\\' || ch_byte < 0x20 {
                        break;
                    }
                    if ch_byte < 0x80 {
                        self.pos += 1;
                    } else {
                        let ch = self.text[self.pos..].chars().next().unwrap();
                        self.pos += ch.len_utf8();
                    }
                    if out.len().saturating_add(self.pos - span_start)
                        > self.limits.max_string_bytes
                    {
                        return Err(StrictJsonError::StringTooLong {
                            limit: self.limits.max_string_bytes,
                        });
                    }
                }
                out.push_str(&self.text[span_start..self.pos]);
            }
            if out.len() > self.limits.max_string_bytes {
                return Err(StrictJsonError::StringTooLong {
                    limit: self.limits.max_string_bytes,
                });
            }
        }
        Err(StrictJsonError::Syntax {
            offset: self.pos,
            detail: "unterminated JSON string".into(),
        })
    }

    fn parse_hex4(&mut self) -> Result<u16, StrictJsonError> {
        let Some(slice) = self.src.get(self.pos..self.pos + 4) else {
            return Err(StrictJsonError::Syntax {
                offset: self.pos,
                detail: "truncated \\uXXXX escape".into(),
            });
        };
        let mut val = 0u16;
        for &b in slice {
            let nibble = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => {
                    return Err(StrictJsonError::Syntax {
                        offset: self.pos,
                        detail: "invalid hex digit in \\uXXXX escape".into(),
                    });
                }
            };
            val = (val << 4) | u16::from(nibble);
        }
        self.pos += 4;
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<StrictJsonValue, StrictJsonError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(StrictJsonError::Syntax {
                    offset: self.pos,
                    detail: "invalid JSON number".into(),
                });
            }
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(StrictJsonError::Syntax {
                    offset: self.pos,
                    detail: "expected digit after decimal point".into(),
                });
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(StrictJsonError::Syntax {
                    offset: self.pos,
                    detail: "expected digit in exponent".into(),
                });
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let slice = &self.text[start..self.pos];
        if is_float {
            let f: f64 = slice.parse().map_err(|_| StrictJsonError::Syntax {
                offset: start,
                detail: "invalid float literal".into(),
            })?;
            if !f.is_finite() {
                return Err(StrictJsonError::Syntax {
                    offset: start,
                    detail: "non-finite JSON number".into(),
                });
            }
            Ok(StrictJsonValue::Float(f))
        } else {
            let i: i64 = slice.parse().map_err(|_| StrictJsonError::Syntax {
                offset: start,
                detail: "integer out of i64 range".into(),
            })?;
            Ok(StrictJsonValue::Int(i))
        }
    }
}

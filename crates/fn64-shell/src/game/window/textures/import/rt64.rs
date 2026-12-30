//! Strict MIT RT64 `rt64.json` (configurationVersion 3, hashVersion 5) parser
//! and deterministic path resolver.
//!
//! Provenance: MIT [RT64 `TEXTURE-PACKS.md`](https://github.com/rt64/rt64/blob/d9817c68ffd7328cd0af383af124971489366e18/TEXTURE-PACKS.md)
//! and `rt64_replacement_database.{h,cpp}` (`docs/rt64/RT64-PORT-AUTHORITY.md`).

use std::collections::BTreeMap;

use fn64_rom_intake::validate_m3_relative_path;

use super::rice::{parse_rice_database_id, parse_rice_png_filename, RiceId};
use super::{
    parse_strict_json, StrictJsonError, StrictJsonLimits, StrictJsonValue, MAX_IMPORT_DEPTH,
    MAX_MAPPING_JSON_BYTES, MAX_MAPPING_ROWS,
};

pub const RT64_CONFIG_VERSION: i64 = 3;
pub const RT64_HASH_VERSION: i64 = 5;

const MAX_RT64_JSON_NODES: usize = 262_144;
const MAX_RT64_STRING_BYTES: usize = 4_096;

pub const UNSUPPORTED_TEXTURE_EXTENSIONS: &[&str] = &["dds", "rtz", "htc", "hts", "htp"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rt64AutoPath {
    Rice,
    Rt64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rt64ShiftFilter {
    pub wildcard: String,
    pub shift: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rt64TextureRow {
    pub row_index: usize,
    pub rt64_hash: Option<String>,
    pub rice_id: Option<RiceId>,
    pub raw_path: Option<String>,
    pub explicit_shift: Option<String>,
    pub row_error: Option<Rt64RowParseError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rt64RowParseError {
    SyntacticInvalid(String),
    Unsupported(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rt64Database {
    pub auto_path: Rt64AutoPath,
    pub default_shift: String,
    pub shift_filters: Vec<Rt64ShiftFilter>,
    pub ignored_hints: Vec<String>,
    pub textures: Vec<Rt64TextureRow>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Rt64ParseError {
    #[error("rt64.json JSON error: {0}")]
    Json(#[from] StrictJsonError),
    #[error("rt64.json syntactic error: {0}")]
    Syntactic(String),
    #[error("rt64.json unsupported configuration: {0}")]
    Unsupported(String),
}

fn normalize_rt64_hex16(raw: &str) -> Result<String, String> {
    if raw.len() != 16 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "hashes.rt64 {raw:?} must be exactly 16 ASCII hex digits"
        ));
    }
    Ok(raw.to_ascii_lowercase())
}

/// Greedy-with-backtracking `*`/`?` wildcard matcher matching RT64's filter
/// semantics (`checkWildcard` over bytes).
pub fn wildcard_matches(text: &str, pattern: &str) -> bool {
    let s = text.as_bytes();
    let p = pattern.as_bytes();
    let (mut si, mut pi) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx: usize = 0;

    while si < s.len() {
        if pi < p.len() && (p[pi] == b'?' || s[si] == p[pi]) {
            si += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_idx = Some(pi);
            match_idx = si;
            pi += 1;
        } else if let Some(star) = star_idx {
            match_idx += 1;
            pi = star + 1;
            si = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn parse_rt64_json(bytes: &[u8]) -> Result<Rt64Database, Rt64ParseError> {
    let value = parse_strict_json(
        bytes,
        StrictJsonLimits {
            max_bytes: MAX_MAPPING_JSON_BYTES,
            max_depth: MAX_IMPORT_DEPTH,
            max_nodes: MAX_RT64_JSON_NODES,
            max_string_bytes: MAX_RT64_STRING_BYTES,
        },
    )?;
    let StrictJsonValue::Object(root) = value else {
        return Err(Rt64ParseError::Syntactic(
            "root of rt64.json must be a JSON object".into(),
        ));
    };

    let mut ignored_hints = Vec::new();
    for key in root.keys() {
        if !matches!(
            key.as_str(),
            "configuration" | "textures" | "operationFilters" | "shiftFilters"
        ) {
            ignored_hints.push(format!("ignored unknown rt64.json top-level field {key:?}"));
        }
    }

    let Some(StrictJsonValue::Object(cfg)) = root.get("configuration") else {
        return Err(Rt64ParseError::Syntactic(
            "missing or non-object 'configuration' section".into(),
        ));
    };

    let config_version = match cfg.get("configurationVersion") {
        Some(StrictJsonValue::Int(v)) => *v,
        Some(_) => {
            return Err(Rt64ParseError::Syntactic(
                "configuration.configurationVersion must be an integer".into(),
            ));
        }
        None => {
            return Err(Rt64ParseError::Unsupported(
                "missing configuration.configurationVersion (expected 3)".into(),
            ));
        }
    };
    if config_version != RT64_CONFIG_VERSION {
        return Err(Rt64ParseError::Unsupported(format!(
            "unsupported configurationVersion {config_version} (expected {RT64_CONFIG_VERSION})"
        )));
    }

    let hash_version = match cfg.get("hashVersion") {
        Some(StrictJsonValue::Int(v)) => *v,
        Some(_) => {
            return Err(Rt64ParseError::Syntactic(
                "configuration.hashVersion must be an integer".into(),
            ));
        }
        None => {
            return Err(Rt64ParseError::Unsupported(
                "missing configuration.hashVersion (expected 5)".into(),
            ));
        }
    };
    if hash_version != RT64_HASH_VERSION {
        return Err(Rt64ParseError::Unsupported(format!(
            "unsupported hashVersion {hash_version} (expected {RT64_HASH_VERSION})"
        )));
    }

    let auto_path = match cfg.get("autoPath") {
        Some(StrictJsonValue::String(s)) if s == "rice" => Rt64AutoPath::Rice,
        Some(StrictJsonValue::String(s)) if s == "rt64" => Rt64AutoPath::Rt64,
        Some(StrictJsonValue::String(other)) => {
            return Err(Rt64ParseError::Unsupported(format!(
                "unsupported configuration.autoPath {other:?} (expected \"rice\" or \"rt64\")"
            )));
        }
        _ => {
            return Err(Rt64ParseError::Syntactic(
                "missing or non-string configuration.autoPath".into(),
            ));
        }
    };

    if let Some(op) = cfg.get("defaultOperation") {
        match op {
            StrictJsonValue::String(s) => {
                ignored_hints.push(format!(
                    "ignored defaultOperation={s:?} (no scheduling guarantee)"
                ));
            }
            _ => {
                return Err(Rt64ParseError::Syntactic(
                    "configuration.defaultOperation must be a string".into(),
                ));
            }
        }
    }

    let default_shift = match cfg.get("defaultShift") {
        None => "none".to_owned(),
        Some(StrictJsonValue::String(s)) => s.clone(),
        Some(_) => {
            return Err(Rt64ParseError::Syntactic(
                "configuration.defaultShift must be a string".into(),
            ));
        }
    };

    if let Some(op_filters) = root.get("operationFilters") {
        match op_filters {
            StrictJsonValue::Array(arr) => {
                if !arr.is_empty() {
                    ignored_hints.push(format!(
                        "ignored {} operationFilters entries (no scheduling guarantee)",
                        arr.len()
                    ));
                }
            }
            _ => {
                return Err(Rt64ParseError::Syntactic(
                    "operationFilters must be an array".into(),
                ));
            }
        }
    }

    let mut shift_filters = Vec::new();
    if let Some(sf) = root.get("shiftFilters") {
        let StrictJsonValue::Array(arr) = sf else {
            return Err(Rt64ParseError::Syntactic(
                "shiftFilters must be an array".into(),
            ));
        };
        for item in arr {
            let StrictJsonValue::Object(obj) = item else {
                return Err(Rt64ParseError::Syntactic(
                    "shiftFilters entry must be an object".into(),
                ));
            };
            let Some(StrictJsonValue::String(wildcard)) = obj.get("wildcard") else {
                return Err(Rt64ParseError::Syntactic(
                    "shiftFilters entry missing string 'wildcard'".into(),
                ));
            };
            let Some(StrictJsonValue::String(shift)) = obj.get("shift") else {
                return Err(Rt64ParseError::Syntactic(
                    "shiftFilters entry missing string 'shift'".into(),
                ));
            };
            shift_filters.push(Rt64ShiftFilter {
                wildcard: wildcard.clone(),
                shift: shift.clone(),
            });
        }
    }

    let Some(StrictJsonValue::Array(tex_arr)) = root.get("textures") else {
        return Err(Rt64ParseError::Syntactic(
            "missing or non-array 'textures' list".into(),
        ));
    };
    if tex_arr.len() > MAX_MAPPING_ROWS {
        return Err(Rt64ParseError::Unsupported(format!(
            "textures list has {} rows (exceeds {MAX_MAPPING_ROWS}-row cap)",
            tex_arr.len()
        )));
    }

    let mut textures = Vec::with_capacity(tex_arr.len());
    for (row_index, item) in tex_arr.iter().enumerate() {
        textures.push(parse_texture_row(row_index, item, &mut ignored_hints));
    }

    Ok(Rt64Database {
        auto_path,
        default_shift,
        shift_filters,
        ignored_hints,
        textures,
    })
}

fn parse_texture_row(
    row_index: usize,
    item: &StrictJsonValue,
    ignored_hints: &mut Vec<String>,
) -> Rt64TextureRow {
    let StrictJsonValue::Object(obj) = item else {
        return Rt64TextureRow {
            row_index,
            rt64_hash: None,
            rice_id: None,
            raw_path: None,
            explicit_shift: None,
            row_error: Some(Rt64RowParseError::SyntacticInvalid(
                "texture entry is not a JSON object".into(),
            )),
        };
    };

    if let Some(StrictJsonValue::String(op)) = obj.get("operation") {
        if ignored_hints.len() < 32 {
            ignored_hints.push(format!("row {row_index}: ignored operation={op:?}"));
        }
    }

    let explicit_shift = match obj.get("shift") {
        None => None,
        Some(StrictJsonValue::String(s)) => Some(s.clone()),
        Some(_) => {
            return Rt64TextureRow {
                row_index,
                rt64_hash: None,
                rice_id: None,
                raw_path: None,
                explicit_shift: None,
                row_error: Some(Rt64RowParseError::SyntacticInvalid(
                    "texture entry 'shift' must be a string".into(),
                )),
            };
        }
    };

    let raw_path = match obj.get("path") {
        None => None,
        Some(StrictJsonValue::String(s)) => Some(s.clone()),
        Some(_) => {
            return Rt64TextureRow {
                row_index,
                rt64_hash: None,
                rice_id: None,
                raw_path: None,
                explicit_shift,
                row_error: Some(Rt64RowParseError::SyntacticInvalid(
                    "texture entry 'path' must be a string".into(),
                )),
            };
        }
    };

    let Some(StrictJsonValue::Object(hashes)) = obj.get("hashes") else {
        return Rt64TextureRow {
            row_index,
            rt64_hash: None,
            rice_id: None,
            raw_path,
            explicit_shift,
            row_error: Some(Rt64RowParseError::SyntacticInvalid(
                "texture entry missing object 'hashes'".into(),
            )),
        };
    };

    // Never allow a pack-authored foreign -> fn64 K table to supply proof.
    for key in hashes.keys() {
        if key != "rt64" && key != "rice" {
            return Rt64TextureRow {
                row_index,
                rt64_hash: None,
                rice_id: None,
                raw_path,
                explicit_shift,
                row_error: Some(Rt64RowParseError::Unsupported(format!(
                    "unsupported hash key {key:?} in rt64.json (only 'rt64' and 'rice' accepted)"
                ))),
            };
        }
    }

    let rt64_hash = match hashes.get("rt64") {
        None => None,
        Some(StrictJsonValue::String(s)) => match normalize_rt64_hex16(s) {
            Ok(norm) => Some(norm),
            Err(detail) => {
                return Rt64TextureRow {
                    row_index,
                    rt64_hash: None,
                    rice_id: None,
                    raw_path,
                    explicit_shift,
                    row_error: Some(Rt64RowParseError::SyntacticInvalid(detail)),
                };
            }
        },
        Some(_) => {
            return Rt64TextureRow {
                row_index,
                rt64_hash: None,
                rice_id: None,
                raw_path,
                explicit_shift,
                row_error: Some(Rt64RowParseError::SyntacticInvalid(
                    "hashes.rt64 must be a string".into(),
                )),
            };
        }
    };

    let rice_id = match hashes.get("rice") {
        None => None,
        Some(StrictJsonValue::String(s)) => match parse_rice_database_id(s) {
            Ok(id) => Some(id),
            Err(err) => {
                return Rt64TextureRow {
                    row_index,
                    rt64_hash,
                    rice_id: None,
                    raw_path,
                    explicit_shift,
                    row_error: Some(Rt64RowParseError::SyntacticInvalid(err.to_string())),
                };
            }
        },
        Some(_) => {
            return Rt64TextureRow {
                row_index,
                rt64_hash,
                rice_id: None,
                raw_path,
                explicit_shift,
                row_error: Some(Rt64RowParseError::SyntacticInvalid(
                    "hashes.rice must be a string".into(),
                )),
            };
        }
    };

    if rt64_hash.is_none() && rice_id.is_none() {
        return Rt64TextureRow {
            row_index,
            rt64_hash: None,
            rice_id: None,
            raw_path,
            explicit_shift,
            row_error: Some(Rt64RowParseError::SyntacticInvalid(
                "hashes object contains neither 'rt64' nor 'rice'".into(),
            )),
        };
    }

    Rt64TextureRow {
        row_index,
        rt64_hash,
        rice_id,
        raw_path,
        explicit_shift,
        row_error: None,
    }
}

impl Rt64Database {
    /// Resolve the effective RT64 shift mode for `resolved_rel_path` (if any)
    /// and `row`. Returns `Ok(())` only when the effective shift is `"none"`.
    pub fn check_shift_supported(
        &self,
        row: &Rt64TextureRow,
        resolved_rel_path: Option<&str>,
    ) -> Result<(), String> {
        let effective = if let Some(explicit) = row.explicit_shift.as_deref() {
            explicit
        } else if let Some(rel) = resolved_rel_path {
            let mut matched: Option<&str> = None;
            for filter in &self.shift_filters {
                if wildcard_matches(rel, &filter.wildcard) {
                    matched = Some(filter.shift.as_str());
                }
            }
            matched.unwrap_or(self.default_shift.as_str())
        } else {
            self.default_shift.as_str()
        };
        if effective == "none" {
            Ok(())
        } else {
            Err(format!(
                "unsupported RT64 shift semantics {effective:?} (only 'none' is supported)"
            ))
        }
    }
}

/// Pre-indexed sorted pack asset directory/archive lookup table built once per
/// preview so resolution never globs or re-walks the filesystem.
#[derive(Clone, Debug, Default)]
pub struct PackFileIndex {
    /// Exact relative path -> lowercase extension (without dot) for all files.
    exact_files: BTreeMap<String, Option<String>>,
    /// Parsed Rice tuple -> sorted list of matching `.png` relative paths.
    rice_png_candidates: BTreeMap<RiceId, Vec<String>>,
    /// Parsed Rice tuple -> sorted list of matching `.dds` relative paths.
    rice_dds_candidates: BTreeMap<RiceId, Vec<String>>,
    /// Lowercase 16-hex stem -> sorted list of matching `.png` relative paths.
    rt64_png_candidates: BTreeMap<String, Vec<String>>,
    /// Lowercase 16-hex stem -> sorted list of matching `.dds` relative paths.
    rt64_dds_candidates: BTreeMap<String, Vec<String>>,
}

impl PackFileIndex {
    pub fn build(sorted_rel_paths: &[String]) -> Self {
        let mut index = Self::default();
        for rel in sorted_rel_paths {
            let file_name = rel.rsplit('/').next().unwrap_or(rel.as_str());
            let ext_lower = file_name
                .rsplit_once('.')
                .map(|(_, ext)| ext.to_ascii_lowercase());
            index.exact_files.insert(rel.clone(), ext_lower.clone());

            match ext_lower.as_deref() {
                Some("png") => {
                    if let Ok(parsed) = parse_rice_png_filename(file_name) {
                        index
                            .rice_png_candidates
                            .entry(parsed.id)
                            .or_default()
                            .push(rel.clone());
                    }
                    if let Some(stem) = file_name.strip_suffix(".png") {
                        if stem.len() == 16 && stem.bytes().all(|b| b.is_ascii_hexdigit()) {
                            index
                                .rt64_png_candidates
                                .entry(stem.to_ascii_lowercase())
                                .or_default()
                                .push(rel.clone());
                        }
                    }
                }
                Some("dds") => {
                    if let Some(stem) = file_name.strip_suffix(".dds") {
                        let synth_png = format!("{stem}.png");
                        if let Ok(parsed) = parse_rice_png_filename(&synth_png) {
                            index
                                .rice_dds_candidates
                                .entry(parsed.id)
                                .or_default()
                                .push(rel.clone());
                        }
                        if stem.len() == 16 && stem.bytes().all(|b| b.is_ascii_hexdigit()) {
                            index
                                .rt64_dds_candidates
                                .entry(stem.to_ascii_lowercase())
                                .or_default()
                                .push(rel.clone());
                        }
                    }
                }
                _ => {}
            }
        }
        index
    }

    pub fn contains(&self, rel: &str) -> bool {
        self.exact_files.contains_key(rel)
    }
}

/// Resolution result for one `rt64.json` row against a [`PackFileIndex`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedAssetPath {
    Matched(String),
    Unmatched(String),
    Ambiguous(String),
    Unsupported(String),
    Unsafe(String),
}

/// Normalize benign relative Windows `\` path separators to `/` and enforce M3
/// relative-path confinement (rejecting absolute/UNC paths, drive letters /
/// NTFS ADS colons, NUL bytes, traversal, trailing dots/spaces, and invalid
/// components).
fn normalize_rt64_explicit_path(raw: &str) -> Result<String, String> {
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(format!(
            "explicit path {raw:?} must be relative, not absolute or UNC"
        ));
    }
    if raw.as_bytes().contains(&0) {
        return Err(format!("explicit path {raw:?} contains NUL byte"));
    }
    if raw.contains(':') {
        return Err(format!(
            "explicit path {raw:?} contains forbidden colon (drive letter or stream)"
        ));
    }
    let normalized = raw.replace('\\', "/");
    if let Err(err) = validate_m3_relative_path(&normalized, false) {
        return Err(format!(
            "explicit path {raw:?} violates confinement: {err}"
        ));
    }
    Ok(normalized)
}

/// Resolve one `rt64.json` row's asset path strictly without globs, normalizing
/// benign relative `\` separators to `/`, probing `<path>.png` then
/// `<path>.ktx2` for extensionless stems, and rejecting confinement violations,
/// DDS precedence conflicts, and unsupported explicit assets.
pub fn resolve_rt64_row_path(
    db: &Rt64Database,
    row: &Rt64TextureRow,
    index: &PackFileIndex,
) -> ResolvedAssetPath {
    let explicit = row.raw_path.as_deref().unwrap_or("");
    if !explicit.is_empty() {
        let normalized = match normalize_rt64_explicit_path(explicit) {
            Ok(path) => path,
            Err(reason) => return ResolvedAssetPath::Unsafe(reason),
        };

        let file_name = normalized.rsplit('/').next().unwrap_or(&normalized);
        if let Some((_stem, ext)) = file_name.rsplit_once('.') {
            let ext_lower = ext.to_ascii_lowercase();
            if UNSUPPORTED_TEXTURE_EXTENSIONS.contains(&ext_lower.as_str()) {
                return ResolvedAssetPath::Unsupported(format!(
                    "explicit asset {normalized:?} uses unsupported format .{ext_lower}"
                ));
            }
            if ext_lower != "png" && ext_lower != "ktx2" {
                return ResolvedAssetPath::Unsupported(format!(
                    "explicit asset {normalized:?} is not a PNG or KTX2 file"
                ));
            }
            let dds_sibling = format!("{}.dds", &normalized[..normalized.len() - ext.len() - 1]);
            if index.contains(&dds_sibling) {
                return ResolvedAssetPath::Unsupported(format!(
                    "DDS precedence conflict: sibling {dds_sibling:?} shadows {normalized:?}"
                ));
            }
            if index.contains(&normalized) {
                return ResolvedAssetPath::Matched(normalized);
            }
            return ResolvedAssetPath::Unmatched(format!(
                "explicit asset {normalized:?} not found in pack"
            ));
        } else {
            // No extension: deterministic stem probe (<path>.png, then <path>.ktx2),
            // failing closed on DDS precedence conflicts or missing files.
            let dds_path = format!("{normalized}.dds");
            if index.contains(&dds_path) {
                return ResolvedAssetPath::Unsupported(format!(
                    "DDS precedence conflict: {dds_path:?} takes precedence in RT64 and DDS is unsupported"
                ));
            }
            let png_path = format!("{normalized}.png");
            if index.contains(&png_path) {
                return ResolvedAssetPath::Matched(png_path);
            }
            let ktx2_path = format!("{normalized}.ktx2");
            if index.contains(&ktx2_path) {
                return ResolvedAssetPath::Matched(ktx2_path);
            }
            if index.contains(&normalized) {
                return ResolvedAssetPath::Unsupported(format!(
                    "explicit asset {normalized:?} has no supported image extension"
                ));
            }
            return ResolvedAssetPath::Unmatched(format!(
                "explicit stem {normalized:?} did not match {png_path:?} or {ktx2_path:?}"
            ));
        }
    }

    // Empty path: require unique exact autoPath candidate by corresponding identifier.
    match db.auto_path {
        Rt64AutoPath::Rt64 => {
            let Some(rt64_hex) = row.rt64_hash.as_deref() else {
                return ResolvedAssetPath::Unmatched(
                    "empty path with autoPath='rt64' requires hashes.rt64".into(),
                );
            };
            if let Some(dds) = index.rt64_dds_candidates.get(rt64_hex) {
                if !dds.is_empty() {
                    return ResolvedAssetPath::Unsupported(format!(
                        "DDS precedence conflict for rt64 hash {rt64_hex}: {:?}",
                        dds[0]
                    ));
                }
            }
            match index.rt64_png_candidates.get(rt64_hex).map(Vec::as_slice) {
                None | Some([]) => ResolvedAssetPath::Unmatched(format!(
                    "no autoPath='rt64' PNG found for {rt64_hex}"
                )),
                Some([only]) => ResolvedAssetPath::Matched(only.clone()),
                Some(many) => ResolvedAssetPath::Ambiguous(format!(
                    "multiple autoPath='rt64' PNG candidates for {rt64_hex}: {}",
                    many.join(", ")
                )),
            }
        }
        Rt64AutoPath::Rice => {
            let Some(rice_id) = row.rice_id.as_ref() else {
                return ResolvedAssetPath::Unmatched(
                    "empty path with autoPath='rice' requires hashes.rice".into(),
                );
            };
            if let Some(dds) = index.rice_dds_candidates.get(rice_id) {
                if !dds.is_empty() {
                    return ResolvedAssetPath::Unsupported(format!(
                        "DDS precedence conflict for Rice tuple {}: {:?}",
                        rice_id.canonical_string(),
                        dds[0]
                    ));
                }
            }
            match index.rice_png_candidates.get(rice_id).map(Vec::as_slice) {
                None | Some([]) => ResolvedAssetPath::Unmatched(format!(
                    "no autoPath='rice' PNG found for {}",
                    rice_id.canonical_string()
                )),
                Some([only]) => ResolvedAssetPath::Matched(only.clone()),
                Some(many) => ResolvedAssetPath::Ambiguous(format!(
                    "multiple autoPath='rice' PNG candidates for {}: {}",
                    rice_id.canonical_string(),
                    many.join(", ")
                )),
            }
        }
    }
}

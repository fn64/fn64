//! Bounded, read-only `.nrm` inspector built on `fn64_rom_intake::BoundedZipArchive`.
//!
//! ## Clean-room provenance
//! - Container framing: PKWARE APPNOTE §§4.3–4.5 (via `fn64-rom-intake`).
//! - Public overview: Mod file(s) (`ZIP` + root `mod.json` + optional assets).
//!
//! ## Security invariants
//! - Zero filesystem extraction, zero temp unpack, zero external programs,
//!   zero deserialization of executable/binary/symbol/relocation payloads, zero
//!   probing beside the archive for sidecar libraries, and zero activation or
//!   routing into M2/M4.
//! - Root `mod.json` capped at 256 KiB, depth <= 16, <= 4,096 nodes, strings
//!   <= 4 KiB, duplicate keys rejected.
//! - Strict allowlist: `mod.json`, optional root `thumb.png` (metadata only),
//!   optional root `rt64.json`, and validated PNG assets. Any other member
//!   (ELF/MIPS binaries, symbol/relocation tables, native libraries, WASM,
//!   scripts, patches, DDS/RTZ/HTC/HTS/HTP, or unrecognized files) classifies
//!   the ENTIRE archive as **inspection-only** with zero importable entries.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use fn64_render_wgpu::texture_pack::MAX_OVERRIDE_FILE_BYTES;
use fn64_rom_intake::{BoundedZipArchive, ZipInspectionError, ZipInspectionLimits};

use super::rt64::UNSUPPORTED_TEXTURE_EXTENSIONS;
use super::{
    parse_strict_json, preflight_png_strict, sha256_bytes, StrictJsonError, StrictJsonLimits,
    StrictJsonValue, MAX_IMPORT_DEPTH, MAX_MAPPING_JSON_BYTES,
};

pub const MAX_MOD_JSON_BYTES: usize = 256 * 1024;
pub const MAX_MOD_JSON_NODES: usize = 4_096;
pub const MAX_MOD_JSON_STRING_BYTES: usize = 4 * 1024;

const MAGIC_ELF: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const MAGIC_WASM: [u8; 4] = [0x00, b'a', b's', b'm'];
const MAGIC_BPS: [u8; 4] = *b"BPS1";
const MAGIC_IPS: [u8; 5] = *b"PATCH";
const MAGIC_VCDIFF: [u8; 4] = [0xD6, 0xC3, 0xC4, 0x00];
const MAGIC_PE_MZ: [u8; 2] = *b"MZ";
const MAGIC_MACHO_BE: [u8; 4] = [0xFE, 0xED, 0xFA, 0xCE];
const MAGIC_MACHO_64_LE: [u8; 4] = [0xCF, 0xFA, 0xED, 0xFE];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NrmManifestMetadata {
    pub id: Option<String>,
    pub game_id: Option<String>,
    pub version: Option<String>,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub authors: Vec<String>,
    pub dependencies: Vec<String>,
    pub unknown_fields: Vec<String>,
    pub metadata_only_reasons: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NrmUnsupportedKind {
    ExecutableBinary,
    SymbolsOrRelocations,
    NativeLibrary,
    WasmModule,
    Script,
    PatchFile,
    UnsupportedTextureContainer,
    InvalidPngAsset,
    UnrecognizedEntry,
}

impl NrmUnsupportedKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::ExecutableBinary => "executable/ELF/MIPS binary",
            Self::SymbolsOrRelocations => "symbols/relocations",
            Self::NativeLibrary => "native library",
            Self::WasmModule => "WebAssembly module",
            Self::Script => "script",
            Self::PatchFile => "patch file",
            Self::UnsupportedTextureContainer => "unsupported texture container",
            Self::InvalidPngAsset => "invalid PNG asset",
            Self::UnrecognizedEntry => "unrecognized entry",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NrmUnsupportedEntry {
    pub path: String,
    pub kind: NrmUnsupportedKind,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NrmPngAsset {
    pub member_index: usize,
    pub path: String,
    pub byte_len: usize,
    pub sha256: [u8; 32],
    pub width: u32,
    pub height: u32,
    pub expanded_with_mips_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NrmThumbnailInfo {
    pub width: u32,
    pub height: u32,
    pub byte_len: usize,
}

#[derive(Clone, Debug)]
pub struct InspectedNrm {
    pub archive: BoundedZipArchive,
    pub manifest: NrmManifestMetadata,
    pub thumbnail: Option<NrmThumbnailInfo>,
    pub rt64_json_member: Option<(usize, [u8; 32])>,
    pub png_assets: Vec<NrmPngAsset>,
    pub unsupported_entries: Vec<NrmUnsupportedEntry>,
    pub inspection_only: bool,
    pub inspection_only_reason: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum NrmInspectionError {
    #[error("unsafe or malformed .nrm ZIP structure: {0}")]
    Zip(#[from] ZipInspectionError),
    #[error(".nrm archive is missing required root mod.json")]
    MissingManifest,
    #[error(".nrm archive contains multiple mod.json entries")]
    DuplicateManifest,
    #[error("root mod.json is malformed: {0}")]
    MalformedManifest(String),
    #[error(".nrm inspection canceled")]
    Canceled,
}

fn check_canceled(cancel: Option<&AtomicBool>) -> Result<(), NrmInspectionError> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        Err(NrmInspectionError::Canceled)
    } else {
        Ok(())
    }
}

pub fn inspect_nrm_file(
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<InspectedNrm, NrmInspectionError> {
    check_canceled(cancel)?;
    let archive = BoundedZipArchive::open_file(path, ZipInspectionLimits::default())?;
    inspect_nrm_archive(archive, cancel)
}

pub fn inspect_nrm_archive(
    archive: BoundedZipArchive,
    cancel: Option<&AtomicBool>,
) -> Result<InspectedNrm, NrmInspectionError> {
    check_canceled(cancel)?;
    let mut mod_json_indices = Vec::new();
    for (idx, m) in archive.members().iter().enumerate() {
        if !m.is_dir && m.name == "mod.json" {
            mod_json_indices.push(idx);
        }
    }
    if mod_json_indices.is_empty() {
        return Err(NrmInspectionError::MissingManifest);
    }
    if mod_json_indices.len() > 1 {
        return Err(NrmInspectionError::DuplicateManifest);
    }

    let manifest_bytes = archive.read_member_bytes(mod_json_indices[0], MAX_MOD_JSON_BYTES)?;
    let manifest = parse_mod_json(&manifest_bytes)?;

    let mut thumbnail: Option<NrmThumbnailInfo> = None;
    let mut rt64_json_member: Option<(usize, [u8; 32])> = None;
    let mut png_assets = Vec::new();
    let mut unsupported_entries = Vec::new();

    // Sort member indices by path for deterministic inspection reports.
    let mut ordered_indices: Vec<usize> = (0..archive.members().len()).collect();
    ordered_indices.sort_by(|&a, &b| archive.members()[a].name.cmp(&archive.members()[b].name));

    for idx in ordered_indices {
        check_canceled(cancel)?;
        let member = &archive.members()[idx];
        if member.is_dir || member.name == "mod.json" {
            continue;
        }
        let path = &member.name;

        if path == "thumb.png" {
            let bytes = archive.read_member_bytes(idx, MAX_OVERRIDE_FILE_BYTES as usize)?;
            match preflight_png_strict(&bytes) {
                Ok((width, height, _)) => {
                    thumbnail = Some(NrmThumbnailInfo {
                        width,
                        height,
                        byte_len: bytes.len(),
                    });
                }
                Err(reason) => {
                    unsupported_entries.push(NrmUnsupportedEntry {
                        path: path.clone(),
                        kind: NrmUnsupportedKind::InvalidPngAsset,
                        reason: format!("thumb.png failed strict PNG validation: {reason}"),
                    });
                }
            }
            continue;
        }

        if path == "rt64.json" {
            let bytes = archive.read_member_bytes(idx, MAX_MAPPING_JSON_BYTES)?;
            rt64_json_member = Some((idx, sha256_bytes(&bytes)));
            continue;
        }

        // Check extension & magic against strict allowlist.
        if let Some((kind, reason)) = classify_disallowed_by_name(path) {
            // Never deserialize executable payloads; classify by name without
            // needing to parse contents.
            unsupported_entries.push(NrmUnsupportedEntry {
                path: path.clone(),
                kind,
                reason,
            });
            continue;
        }

        if path.to_ascii_lowercase().ends_with(".png") {
            let bytes = archive.read_member_bytes(idx, MAX_OVERRIDE_FILE_BYTES as usize)?;
            if let Some((kind, reason)) = classify_disallowed_by_magic(&bytes) {
                unsupported_entries.push(NrmUnsupportedEntry {
                    path: path.clone(),
                    kind,
                    reason: format!("disguised under .png extension: {reason}"),
                });
                continue;
            }
            match preflight_png_strict(&bytes) {
                Ok((width, height, expanded_with_mips_bytes)) => {
                    png_assets.push(NrmPngAsset {
                        member_index: idx,
                        path: path.clone(),
                        byte_len: bytes.len(),
                        sha256: sha256_bytes(&bytes),
                        width,
                        height,
                        expanded_with_mips_bytes,
                    });
                }
                Err(reason) => {
                    unsupported_entries.push(NrmUnsupportedEntry {
                        path: path.clone(),
                        kind: NrmUnsupportedKind::InvalidPngAsset,
                        reason,
                    });
                }
            }
            continue;
        }

        // Any other member is unrecognized/unsupported; inspect at most 16 bytes
        // of magic only if small to give an accurate kind label without parsing
        // executable structures.
        let (kind, reason) = if member.uncompressed_size <= 16 * 1024 * 1024 {
            match archive.read_member_bytes(idx, 16 * 1024 * 1024) {
                Ok(bytes) => classify_disallowed_by_magic(&bytes).unwrap_or((
                    NrmUnsupportedKind::UnrecognizedEntry,
                    "entry is outside the M3 texture-asset allowlist".into(),
                )),
                Err(err) => return Err(NrmInspectionError::Zip(err)),
            }
        } else {
            (
                NrmUnsupportedKind::UnrecognizedEntry,
                "entry is outside the M3 texture-asset allowlist".into(),
            )
        };
        unsupported_entries.push(NrmUnsupportedEntry {
            path: path.clone(),
            kind,
            reason,
        });
    }

    let (inspection_only, inspection_only_reason) = if !unsupported_entries.is_empty() {
        (
            true,
            Some(format!(
                "mixed .nrm archive contains {} unsupported entry/entries; marked inspection-only (0 imported)",
                unsupported_entries.len()
            )),
        )
    } else if !manifest.metadata_only_reasons.is_empty() {
        (
            true,
            Some(format!(
                "metadata-only .nrm: {}",
                manifest.metadata_only_reasons.join("; ")
            )),
        )
    } else if png_assets.is_empty() && rt64_json_member.is_none() {
        (
            true,
            Some("manifest-only .nrm archive contains no texture assets (inspection-only)".into()),
        )
    } else {
        (false, None)
    };

    Ok(InspectedNrm {
        archive,
        manifest,
        thumbnail,
        rt64_json_member,
        png_assets,
        unsupported_entries,
        inspection_only,
        inspection_only_reason,
    })
}

fn parse_mod_json(bytes: &[u8]) -> Result<NrmManifestMetadata, NrmInspectionError> {
    let val = parse_strict_json(
        bytes,
        StrictJsonLimits {
            max_bytes: MAX_MOD_JSON_BYTES,
            max_depth: MAX_IMPORT_DEPTH,
            max_nodes: MAX_MOD_JSON_NODES,
            max_string_bytes: MAX_MOD_JSON_STRING_BYTES,
        },
    )
    .map_err(|err: StrictJsonError| NrmInspectionError::MalformedManifest(err.to_string()))?;

    let StrictJsonValue::Object(obj) = val else {
        return Err(NrmInspectionError::MalformedManifest(
            "root mod.json must be a JSON object".into(),
        ));
    };

    let mut metadata_only_reasons = Vec::new();
    let mut unknown_fields = Vec::new();
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "id" | "mod_id"
                | "game_id"
                | "version"
                | "display_name"
                | "description"
                | "authors"
                | "dependencies"
        ) {
            unknown_fields.push(key.clone());
        }
    }

    let has_id = obj.contains_key("id");
    let has_mod_id = obj.contains_key("mod_id");
    let id = match (has_id, has_mod_id) {
        (true, true) => {
            metadata_only_reasons
                .push("mod.json specifies both 'id' and 'mod_id' (expected exactly one)".into());
            None
        }
        (false, false) => {
            metadata_only_reasons.push("mod.json missing 'id' or 'mod_id'".into());
            None
        }
        (true, false) => extract_nonempty_string(&obj, "id", &mut metadata_only_reasons),
        (false, true) => extract_nonempty_string(&obj, "mod_id", &mut metadata_only_reasons),
    };

    let game_id = extract_nonempty_string(&obj, "game_id", &mut metadata_only_reasons);
    let version = extract_nonempty_string(&obj, "version", &mut metadata_only_reasons);
    let display_name = extract_optional_string(&obj, "display_name", &mut metadata_only_reasons);
    let description = extract_optional_string(&obj, "description", &mut metadata_only_reasons);
    let authors = extract_string_array(&obj, "authors", &mut metadata_only_reasons);
    let dependencies = extract_string_array(&obj, "dependencies", &mut metadata_only_reasons);

    if !dependencies.is_empty() {
        metadata_only_reasons.push(format!(
            "unresolved mod dependencies ({})",
            dependencies.join(", ")
        ));
    }

    Ok(NrmManifestMetadata {
        id,
        game_id,
        version,
        display_name,
        description,
        authors,
        dependencies,
        unknown_fields,
        metadata_only_reasons,
    })
}

fn extract_nonempty_string(
    obj: &BTreeMap<String, StrictJsonValue>,
    field: &str,
    reasons: &mut Vec<String>,
) -> Option<String> {
    match obj.get(field) {
        Some(StrictJsonValue::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(StrictJsonValue::String(_)) => {
            reasons.push(format!("mod.json field {field:?} is empty"));
            None
        }
        Some(_) => {
            reasons.push(format!("mod.json field {field:?} is not a scalar string"));
            None
        }
        None => {
            reasons.push(format!("mod.json missing required field {field:?}"));
            None
        }
    }
}

fn extract_optional_string(
    obj: &BTreeMap<String, StrictJsonValue>,
    field: &str,
    reasons: &mut Vec<String>,
) -> Option<String> {
    match obj.get(field) {
        None => None,
        Some(StrictJsonValue::String(s)) => Some(s.clone()),
        Some(_) => {
            reasons.push(format!("mod.json optional field {field:?} is not a string"));
            None
        }
    }
}

fn extract_string_array(
    obj: &BTreeMap<String, StrictJsonValue>,
    field: &str,
    reasons: &mut Vec<String>,
) -> Vec<String> {
    match obj.get(field) {
        None => Vec::new(),
        Some(StrictJsonValue::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    StrictJsonValue::String(s) => out.push(s.clone()),
                    _ => {
                        reasons.push(format!(
                            "mod.json array {field:?} contains non-string element"
                        ));
                        return Vec::new();
                    }
                }
            }
            out
        }
        Some(_) => {
            reasons.push(format!("mod.json field {field:?} is not a string array"));
            Vec::new()
        }
    }
}

fn classify_disallowed_by_name(path: &str) -> Option<(NrmUnsupportedKind, String)> {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    let lower_name = file_name.to_ascii_lowercase();
    if lower_name.contains("syms")
        || lower_name.contains("reloc")
        || lower_name.contains("exports")
        || lower_name.contains("imports")
    {
        return Some((
            NrmUnsupportedKind::SymbolsOrRelocations,
            "symbol/relocation/export table is not supported by M3 texture import".into(),
        ));
    }

    let ext = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())?;
    match ext.as_str() {
        "elf" | "o" | "obj" | "bin" | "mips" | "exe" => Some((
            NrmUnsupportedKind::ExecutableBinary,
            format!("binary/executable file (.{ext}) is unsupported"),
        )),
        "so" | "dll" | "dylib" | "a" | "lib" => Some((
            NrmUnsupportedKind::NativeLibrary,
            format!("native library (.{ext}) is unsupported"),
        )),
        "syms" | "sym" | "reloc" | "map" => Some((
            NrmUnsupportedKind::SymbolsOrRelocations,
            format!("symbol/relocation file (.{ext}) is unsupported"),
        )),
        "wasm" | "wat" => Some((
            NrmUnsupportedKind::WasmModule,
            format!("WebAssembly module (.{ext}) is unsupported in .nrm inspection"),
        )),
        "lua" | "js" | "mjs" | "ts" | "py" | "sh" | "bat" | "ps1" => Some((
            NrmUnsupportedKind::Script,
            format!("script file (.{ext}) is unsupported"),
        )),
        "bps" | "ips" | "vcdiff" | "xdelta" | "ups" | "ppf" => Some((
            NrmUnsupportedKind::PatchFile,
            format!("patch file (.{ext}) is unsupported in .nrm inspection"),
        )),
        other if UNSUPPORTED_TEXTURE_EXTENSIONS.contains(&other) => Some((
            NrmUnsupportedKind::UnsupportedTextureContainer,
            format!("texture container .{other} is unsupported"),
        )),
        _ => None,
    }
}

fn classify_disallowed_by_magic(bytes: &[u8]) -> Option<(NrmUnsupportedKind, String)> {
    if bytes.starts_with(&MAGIC_ELF) {
        return Some((
            NrmUnsupportedKind::ExecutableBinary,
            "ELF binary signature detected".into(),
        ));
    }
    if bytes.starts_with(&MAGIC_WASM) {
        return Some((
            NrmUnsupportedKind::WasmModule,
            "WebAssembly binary signature detected".into(),
        ));
    }
    if bytes.starts_with(&MAGIC_BPS)
        || bytes.starts_with(&MAGIC_IPS)
        || bytes.starts_with(&MAGIC_VCDIFF)
    {
        return Some((
            NrmUnsupportedKind::PatchFile,
            "ROM patch signature detected".into(),
        ));
    }
    if bytes.starts_with(&MAGIC_PE_MZ)
        || bytes.starts_with(&MAGIC_MACHO_BE)
        || bytes.starts_with(&MAGIC_MACHO_64_LE)
    {
        return Some((
            NrmUnsupportedKind::NativeLibrary,
            "native executable/library signature detected".into(),
        ));
    }
    None
}

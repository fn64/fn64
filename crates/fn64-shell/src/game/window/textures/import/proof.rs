//! Zero-guess join, manual dump-to-replacement pairing, canonical
//! `fn64.pack.tree.v1` hashing, atomic non-clobbering staging, and
//! generation-checked F1 commit for M3 texture imports.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use fn64_render_wgpu::texture_pack::{
    decode_ktx2, encode_rgba8_png, expanded_rgba8_with_mips_bytes, rom_textures_dir,
    ForeignHashAlgorithm, ObservedOriginalTile, RomSha256, StagedTexturePack, TextureHash,
    TexturePackError, TexturePackScanReport, TileObservationSnapshot, MAX_OVERRIDE_FILE_BYTES,
    RT64_V5_HASH_VERSION,
};
use fn64_render_wgpu::PresentationGeometryControl;
use fn64_rom_intake::{validate_m3_relative_path, BoundedZipArchive, ZipInspectionLimits};
use sha2::{Digest, Sha256};

#[cfg(test)]
use super::nrm::inspect_nrm_archive;
use super::nrm::{
    inspect_nrm_file, NrmInspectionError, NrmManifestMetadata, NrmThumbnailInfo,
};
use super::rice::{looks_like_rice_png, parse_rice_png_filename};
use super::rt64::{
    parse_rt64_json, resolve_rt64_row_path, PackFileIndex, ResolvedAssetPath, Rt64RowParseError,
    UNSUPPORTED_TEXTURE_EXTENSIONS,
};
use super::{
    decode_png_strict, hex_encode_32, preflight_png_strict, sha256_bytes,
    MAX_AGGREGATE_EXPANDED_PIXEL_BYTES, MAX_IMPORT_DEPTH, MAX_IMPORT_FILES,
    MAX_IMPORT_INPUT_BYTES, MAX_MAPPING_JSON_BYTES,
};

const PACK_TREE_DOMAIN_V1: &[u8] = b"fn64.pack.tree.v1\0";
static NEXT_IMPORT_JOB_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

/// Canonical `fn64.pack.tree.v1` SHA-256 hash over `(filename, length, file_sha)`
/// sorted by filename bytes.
///
/// Encoding (matching M2.3 & M3.2):
/// - ASCII domain `b"fn64.pack.tree.v1\0"`
/// - `u32` big-endian entry count
/// - For each sorted entry: `u32be` filename byte length + UTF-8 bytes + `u64be`
///   file length + raw 32-byte file SHA-256.
pub fn compute_pack_tree_sha256(entries: &[(String, u64, [u8; 32])]) -> String {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut hasher = Sha256::new();
    hasher.update(PACK_TREE_DOMAIN_V1);
    hasher.update((sorted.len() as u32).to_be_bytes());
    for (name, len, sha) in &sorted {
        hasher.update((name.len() as u32).to_be_bytes());
        hasher.update(name.as_bytes());
        hasher.update(len.to_be_bytes());
        hasher.update(sha);
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    hex_encode_32(&out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProofKind {
    NativeKeyObserved,
    NativeKeyUnverified,
    Rt64V5Observed { rt64_hash: String },
    Rt64V5WithRiceLocator { rt64_hash: String, rice_id: String },
    LocalRiceObserved { rice_id: String, version: u32 },
}

impl ProofKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::NativeKeyObserved => "proven (native observed)",
            Self::NativeKeyUnverified => "proven (native unverified)",
            Self::Rt64V5Observed { .. } => "proven (RT64 v5)",
            Self::Rt64V5WithRiceLocator { .. } => "proven (RT64 v5 + Rice path)",
            Self::LocalRiceObserved { .. } => "proven (local Rice observation)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportRowStatus {
    Proven {
        target_key: TextureHash,
        full_source_digest: Option<[u8; 32]>,
        source_width: Option<u32>,
        source_height: Option<u32>,
        replacement_sha256: [u8; 32],
        replacement_width: u32,
        replacement_height: u32,
        proof_kind: ProofKind,
    },
    Manual {
        target_key: TextureHash,
        full_source_digest: [u8; 32],
        source_width: u32,
        source_height: u32,
        replacement_sha256: [u8; 32],
        replacement_width: u32,
        replacement_height: u32,
        dump_sha256: [u8; 32],
    },
    Unmatched {
        reason: String,
    },
    Ambiguous {
        reason: String,
    },
    Unsupported {
        reason: String,
    },
    SyntacticInvalid {
        reason: String,
    },
    Unsafe {
        reason: String,
    },
}

impl ImportRowStatus {
    pub const fn category(&self) -> &'static str {
        match self {
            Self::Proven { .. } => "proven",
            Self::Manual { .. } => "manual",
            Self::Unmatched { .. } => "unmatched",
            Self::Ambiguous { .. } => "ambiguous",
            Self::Unsupported { .. } => "unsupported",
            Self::SyntacticInvalid { .. } => "invalid",
            Self::Unsafe { .. } => "unsafe",
        }
    }

    pub const fn is_importable(&self) -> bool {
        matches!(self, Self::Proven { .. } | Self::Manual { .. })
    }

    pub fn target_key(&self) -> Option<TextureHash> {
        match self {
            Self::Proven { target_key, .. } | Self::Manual { target_key, .. } => Some(*target_key),
            _ => None,
        }
    }

    pub fn replacement_sha256(&self) -> Option<[u8; 32]> {
        match self {
            Self::Proven {
                replacement_sha256, ..
            }
            | Self::Manual {
                replacement_sha256, ..
            } => Some(*replacement_sha256),
            _ => None,
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::Proven {
                replacement_width,
                replacement_height,
                proof_kind,
                ..
            } => format!(
                "{} / {replacement_width}x{replacement_height}",
                proof_kind.label()
            ),
            Self::Manual {
                source_width,
                source_height,
                replacement_width,
                replacement_height,
                ..
            } => format!(
                "manual pairing ({source_width}x{source_height} -> {replacement_width}x{replacement_height})"
            ),
            Self::Unmatched { reason }
            | Self::Ambiguous { reason }
            | Self::Unsupported { reason }
            | Self::SyntacticInvalid { reason }
            | Self::Unsafe { reason } => reason.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportPreviewRow {
    pub row_id: usize,
    pub source_path: String,
    pub member_index: Option<usize>,
    pub status: ImportRowStatus,
    pub coalesced_duplicates: usize,
    pub selected: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportStatusCounts {
    pub proven: usize,
    pub observed_native: usize,
    pub unverified_native: usize,
    pub manual: usize,
    pub unmatched: usize,
    pub ambiguous: usize,
    pub unsupported: usize,
    pub syntactic_invalid: usize,
    pub unsafe_count: usize,
    pub coalesced_duplicates: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinnedImportSource {
    Directory {
        root: PathBuf,
        rt64_json_sha256: Option<[u8; 32]>,
    },
    NrmArchive {
        path: Option<PathBuf>,
        label: String,
        archive_sha256: [u8; 32],
    },
    ManualPair {
        dump_path: PathBuf,
        dump_sha256: [u8; 32],
        replacement_path: PathBuf,
        replacement_sha256: [u8; 32],
    },
}

/// Read-only preview pinning `D`, starting F1 generation, observation revision,
/// job ID, selected rows, and every source SHA-256 digest.
#[derive(Clone, Debug)]
pub struct PinnedImportPreview {
    pub job_id: u64,
    pub rom_sha: RomSha256,
    pub starting_generation: u64,
    pub observation_revision: u64,
    pub source_label: String,
    pub source: PinnedImportSource,
    pub nrm_manifest: Option<NrmManifestMetadata>,
    pub nrm_thumbnail: Option<NrmThumbnailInfo>,
    pub inspection_only: bool,
    pub inspection_only_reason: Option<String>,
    pub rows: Vec<ImportPreviewRow>,
    pub counts: ImportStatusCounts,
    pub ignored_hints: Vec<String>,
    pub has_blocking_unsafe_or_malformed: bool,
    pub requires_subset_approval: bool,
    pub uses_automatic_proof: bool,
}

impl PinnedImportPreview {
    pub fn selected_importable_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| r.selected && r.status.is_importable())
            .count()
    }

    pub fn confirm_blocked_reason(&self, subset_approved: bool, pinned_session: bool) -> Option<String> {
        if pinned_session {
            return Some("Hot texture replacement is disabled for this pinned session.".into());
        }
        if self.inspection_only {
            return Some(
                self.inspection_only_reason
                    .clone()
                    .unwrap_or_else(|| "Inspection-only archive cannot be imported.".into()),
            );
        }
        if self.has_blocking_unsafe_or_malformed {
            return Some(
                "Unsafe or malformed input blocks this import; resolve errors before confirming."
                    .into(),
            );
        }
        if self.selected_importable_count() == 0 {
            return Some("No proven or manual rows are selected for import.".into());
        }
        if self.requires_subset_approval && !subset_approved {
            return Some(
                "Approve excluding unmatched/unsupported rows to import the proven subset.".into(),
            );
        }
        None
    }
}

#[derive(Clone, Debug)]
pub struct StagedImportCommit {
    pub staged: StagedTexturePack,
    pub pack_dir: PathBuf,
    pub tree_sha256: String,
    pub expected_generation: u64,
}

#[derive(Clone, Debug)]
pub struct CommittedImport {
    pub pack_dir: PathBuf,
    pub tree_sha256: String,
    pub report: TexturePackScanReport,
}

#[derive(Debug, thiserror::Error)]
pub enum TextureImportError {
    #[error("import blocked: {0}")]
    Blocked(String),
    #[error("stale session pin: {0}")]
    StalePin(String),
    #[error("source file changed after preview: {0}")]
    SourceChanged(String),
    #[error("existing import tree failed verification at {path}: {reason}")]
    ExistingTreeCorrupt { path: PathBuf, reason: String },
    #[error("texture pack commit error: {0}")]
    Pack(#[from] TexturePackError),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

fn read_confined_file_bounded(
    root: &Path,
    canonical_root: &Path,
    rel: &str,
    limit: u64,
) -> Result<Vec<u8>, String> {
    if let Err(err) = validate_m3_relative_path(rel, false) {
        return Err(format!("unsafe relative path {rel:?}: {err}"));
    }
    let full = root.join(rel);
    // Walk ancestors inside root to forbid symlinks along the path.
    let mut cur = root.to_path_buf();
    for comp in rel.split('/') {
        cur.push(comp);
        let meta = fs::symlink_metadata(&cur)
            .map_err(|e| format!("cannot stat {}: {e}", cur.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink forbidden at {rel:?}"));
        }
    }
    let canonical = fs::canonicalize(&full)
        .map_err(|e| format!("cannot resolve {}: {e}", full.display()))?;
    if !canonical.starts_with(canonical_root) {
        return Err(format!("path {rel:?} escapes pack root"));
    }
    read_regular_file_bounded(&full, limit)
}

fn read_regular_file_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let sym = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
    if sym.file_type().is_symlink() || !sym.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let file = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat open file {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > limit {
        return Err(format!(
            "{} ({} bytes) exceeds {limit}-byte cap",
            path.display(),
            meta.len()
        ));
    }
    let mut out = Vec::with_capacity(meta.len().min(limit) as usize);
    let mut limited = file.take(limit.saturating_add(1));
    limited
        .read_to_end(&mut out)
        .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
    if out.len() as u64 > limit {
        return Err(format!(
            "{} exceeds {limit}-byte cap during read",
            path.display()
        ));
    }
    Ok(out)
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<(), TextureImportError> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        Err(TextureImportError::Pack(TexturePackError::StagingCanceled))
    } else {
        Ok(())
    }
}

/// Preview an unpacked local directory (native F1 PNGs, RT64 `rt64.json`, or
/// Rice-named PNGs). Strictly read-only (zero writes) and cooperatively
/// cancelable.
pub fn preview_directory_import(
    dir: &Path,
    rom_sha: &RomSha256,
    control: &PresentationGeometryControl,
    cancel: Option<&AtomicBool>,
) -> Result<PinnedImportPreview, TextureImportError> {
    check_cancel(cancel)?;
    let job_id = NEXT_IMPORT_JOB_ID.fetch_add(1, Ordering::Relaxed);
    let starting_generation = control.texture_pack().overrides_generation();
    let observations = control.tile_observations_snapshot();
    let observation_revision = observations.revision;

    let dir_meta = fs::symlink_metadata(dir).map_err(|source| TextureImportError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(TextureImportError::Blocked(format!(
            "{} is not an ordinary local directory",
            dir.display()
        )));
    }
    let canonical_root = fs::canonicalize(dir).map_err(|source| TextureImportError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    let mut rel_files: Vec<String> = Vec::new();
    let mut rows: Vec<ImportPreviewRow> = Vec::new();
    let mut total_input_bytes = 0u64;
    let mut total_expanded_bytes = 0u64;
    let mut seen_lower: HashSet<String> = HashSet::new();

    walk_directory_bounded(
        dir,
        &canonical_root,
        dir,
        "",
        0,
        cancel,
        &mut rel_files,
        &mut rows,
        &mut total_input_bytes,
        &mut seen_lower,
    )?;
    rel_files.sort();

    let mut ignored_hints = Vec::new();
    let mut rt64_json_sha = None;

    if rel_files.iter().any(|p| p == "rt64.json") {
        check_cancel(cancel)?;
        let json_bytes = read_confined_file_bounded(
            dir,
            &canonical_root,
            "rt64.json",
            MAX_MAPPING_JSON_BYTES as u64,
        )
        .map_err(TextureImportError::Blocked)?;
        rt64_json_sha = Some(sha256_bytes(&json_bytes));
        let db = match parse_rt64_json(&json_bytes) {
            Ok(db) => db,
            Err(err) => {
                let status = match &err {
                    super::rt64::Rt64ParseError::Unsupported(_) => ImportRowStatus::Unsupported {
                        reason: err.to_string(),
                    },
                    _ => ImportRowStatus::SyntacticInvalid {
                        reason: err.to_string(),
                    },
                };
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: "rt64.json".into(),
                    member_index: None,
                    status,
                    coalesced_duplicates: 0,
                    selected: false,
                });
                return Ok(finalize_preview(
                    job_id,
                    rom_sha.clone(),
                    starting_generation,
                    observation_revision,
                    dir.display().to_string(),
                    PinnedImportSource::Directory {
                        root: dir.to_path_buf(),
                        rt64_json_sha256: rt64_json_sha,
                    },
                    None,
                    None,
                    false,
                    None,
                    rows,
                    ignored_hints,
                ));
            }
        };
        ignored_hints.extend(db.ignored_hints.clone());
        let file_index = PackFileIndex::build(&rel_files);

        evaluate_rt64_database(
            &db,
            &file_index,
            rom_sha,
            &observations,
            cancel,
            &mut total_expanded_bytes,
            &mut rows,
            |rel| {
                read_confined_file_bounded(dir, &canonical_root, rel, MAX_OVERRIDE_FILE_BYTES)
                    .map(|bytes| (None, bytes))
            },
        )?;
    } else {
        // No rt64.json: evaluate native F1 `<K>.png`, unsupported formats, and
        // Rice-named PNGs (joined only if local Rice observation exists).
        for rel in &rel_files {
            check_cancel(cancel)?;
            let file_name = rel.rsplit('/').next().unwrap_or(rel.as_str());
            let ext_lower = file_name
                .rsplit_once('.')
                .map(|(_, e)| e.to_ascii_lowercase());
            match ext_lower.as_deref() {
                Some(ext) if UNSUPPORTED_TEXTURE_EXTENSIONS.contains(&ext) => {
                    rows.push(ImportPreviewRow {
                        row_id: rows.len(),
                        source_path: rel.clone(),
                        member_index: None,
                        status: ImportRowStatus::Unsupported {
                            reason: format!("unsupported texture format .{ext}"),
                        },
                        coalesced_duplicates: 0,
                        selected: false,
                    });
                }
                Some("png") => {
                    let bytes = match read_confined_file_bounded(
                        dir,
                        &canonical_root,
                        rel,
                        MAX_OVERRIDE_FILE_BYTES,
                    ) {
                        Ok(b) => b,
                        Err(reason) => {
                            rows.push(ImportPreviewRow {
                                row_id: rows.len(),
                                source_path: rel.clone(),
                                member_index: None,
                                status: ImportRowStatus::Unsafe { reason },
                                coalesced_duplicates: 0,
                                selected: false,
                            });
                            continue;
                        }
                    };
                    let status = classify_standalone_png(
                        file_name,
                        &bytes,
                        rom_sha,
                        &observations,
                        &mut total_expanded_bytes,
                    );
                    let selected = status.is_importable();
                    rows.push(ImportPreviewRow {
                        row_id: rows.len(),
                        source_path: rel.clone(),
                        member_index: None,
                        status,
                        coalesced_duplicates: 0,
                        selected,
                    });
                }
                _ => {
                    // Never scan unrelated JSON or unknown files to guess format.
                    rows.push(ImportPreviewRow {
                        row_id: rows.len(),
                        source_path: rel.clone(),
                        member_index: None,
                        status: ImportRowStatus::Unsupported {
                            reason: "unrecognized non-PNG file (no format inference)".into(),
                        },
                        coalesced_duplicates: 0,
                        selected: false,
                    });
                }
            }
        }
    }

    Ok(finalize_preview(
        job_id,
        rom_sha.clone(),
        starting_generation,
        observation_revision,
        dir.display().to_string(),
        PinnedImportSource::Directory {
            root: dir.to_path_buf(),
            rt64_json_sha256: rt64_json_sha,
        },
        None,
        None,
        false,
        None,
        rows,
        ignored_hints,
    ))
}

#[allow(clippy::too_many_arguments)]
fn walk_directory_bounded(
    root: &Path,
    canonical_root: &Path,
    dir: &Path,
    rel_prefix: &str,
    depth: usize,
    cancel: Option<&AtomicBool>,
    rel_files: &mut Vec<String>,
    rows: &mut Vec<ImportPreviewRow>,
    total_input_bytes: &mut u64,
    seen_lower: &mut HashSet<String>,
) -> Result<(), TextureImportError> {
    check_cancel(cancel)?;
    if depth > MAX_IMPORT_DEPTH {
        rows.push(ImportPreviewRow {
            row_id: rows.len(),
            source_path: rel_prefix.to_owned(),
            member_index: None,
            status: ImportRowStatus::Unsafe {
                reason: format!("directory nesting exceeds depth {MAX_IMPORT_DEPTH}"),
            },
            coalesced_duplicates: 0,
            selected: false,
        });
        return Ok(());
    }
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => {
            rows.push(ImportPreviewRow {
                row_id: rows.len(),
                source_path: rel_prefix.to_owned(),
                member_index: None,
                status: ImportRowStatus::Unsafe {
                    reason: format!("cannot read directory: {err}"),
                },
                coalesced_duplicates: 0,
                selected: false,
            });
            return Ok(());
        }
    };
    let mut entries = Vec::new();
    for entry in read_dir {
        check_cancel(cancel)?;
        match entry {
            Ok(e) => entries.push((e.file_name(), e.path())),
            Err(err) => {
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: rel_prefix.to_owned(),
                    member_index: None,
                    status: ImportRowStatus::Unsafe {
                        reason: format!("directory entry read error: {err}"),
                    },
                    coalesced_duplicates: 0,
                    selected: false,
                });
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name_os, path) in entries {
        check_cancel(cancel)?;
        let name = name_os.to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        let sym_meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: rel,
                    member_index: None,
                    status: ImportRowStatus::Unsafe {
                        reason: format!("unreadable metadata: {err}"),
                    },
                    coalesced_duplicates: 0,
                    selected: false,
                });
                continue;
            }
        };
        if sym_meta.file_type().is_symlink() {
            rows.push(ImportPreviewRow {
                row_id: rows.len(),
                source_path: rel,
                member_index: None,
                status: ImportRowStatus::Unsafe {
                    reason: "symlinks are forbidden in import sources".into(),
                },
                coalesced_duplicates: 0,
                selected: false,
            });
            continue;
        }
        if let Err(err) = validate_m3_relative_path(&rel, false) {
            rows.push(ImportPreviewRow {
                row_id: rows.len(),
                source_path: rel,
                member_index: None,
                status: ImportRowStatus::Unsafe {
                    reason: format!("path violates M3 confinement: {err}"),
                },
                coalesced_duplicates: 0,
                selected: false,
            });
            continue;
        }
        if !seen_lower.insert(rel.to_ascii_lowercase()) {
            rows.push(ImportPreviewRow {
                row_id: rows.len(),
                source_path: rel,
                member_index: None,
                status: ImportRowStatus::Unsafe {
                    reason: "case-colliding path in import directory".into(),
                },
                coalesced_duplicates: 0,
                selected: false,
            });
            continue;
        }
        if sym_meta.is_dir() {
            walk_directory_bounded(
                root,
                canonical_root,
                &path,
                &rel,
                depth + 1,
                cancel,
                rel_files,
                rows,
                total_input_bytes,
                seen_lower,
            )?;
            continue;
        }
        if !sym_meta.is_file() {
            rows.push(ImportPreviewRow {
                row_id: rows.len(),
                source_path: rel,
                member_index: None,
                status: ImportRowStatus::Unsafe {
                    reason: "non-regular filesystem entry".into(),
                },
                coalesced_duplicates: 0,
                selected: false,
            });
            continue;
        }
        if rel_files.len() >= MAX_IMPORT_FILES {
            rows.push(ImportPreviewRow {
                row_id: rows.len(),
                source_path: rel,
                member_index: None,
                status: ImportRowStatus::Unsafe {
                    reason: format!("import file count exceeds {MAX_IMPORT_FILES}-file cap"),
                },
                coalesced_duplicates: 0,
                selected: false,
            });
            return Ok(());
        }
        *total_input_bytes = total_input_bytes.saturating_add(sym_meta.len());
        if *total_input_bytes > MAX_IMPORT_INPUT_BYTES {
            rows.push(ImportPreviewRow {
                row_id: rows.len(),
                source_path: rel,
                member_index: None,
                status: ImportRowStatus::Unsafe {
                    reason: format!(
                        "aggregate input bytes exceed {MAX_IMPORT_INPUT_BYTES}-byte cap"
                    ),
                },
                coalesced_duplicates: 0,
                selected: false,
            });
            return Ok(());
        }
        rel_files.push(rel);
    }
    Ok(())
}

fn map_nrm_error(err: NrmInspectionError) -> TextureImportError {
    match err {
        NrmInspectionError::Canceled => TextureImportError::Pack(TexturePackError::StagingCanceled),
        other => TextureImportError::Blocked(other.to_string()),
    }
}

/// Inspect a user-selected `.nrm` archive from disk (strictly read-only, zero
/// extraction, zero code execution, cooperatively cancelable).
pub fn preview_nrm_file_import(
    path: &Path,
    rom_sha: &RomSha256,
    control: &PresentationGeometryControl,
    cancel: Option<&AtomicBool>,
) -> Result<PinnedImportPreview, TextureImportError> {
    let inspected = inspect_nrm_file(path, cancel).map_err(map_nrm_error)?;
    build_nrm_preview(
        Some(path.to_path_buf()),
        path.display().to_string(),
        inspected,
        rom_sha,
        control,
        cancel,
    )
}

/// Inspect an in-memory `.nrm` archive (for synthetic tests and re-verification).
#[cfg(test)]
pub fn preview_nrm_bytes_import(
    label: impl Into<String>,
    raw: Vec<u8>,
    rom_sha: &RomSha256,
    control: &PresentationGeometryControl,
    cancel: Option<&AtomicBool>,
) -> Result<PinnedImportPreview, TextureImportError> {
    check_cancel(cancel)?;
    let archive = BoundedZipArchive::from_bytes(raw, ZipInspectionLimits::default())
        .map_err(|err| TextureImportError::Blocked(err.to_string()))?;
    let inspected = inspect_nrm_archive(archive, cancel).map_err(map_nrm_error)?;
    build_nrm_preview(None, label.into(), inspected, rom_sha, control, cancel)
}

fn build_nrm_preview(
    path: Option<PathBuf>,
    source_label: String,
    inspected: super::nrm::InspectedNrm,
    rom_sha: &RomSha256,
    control: &PresentationGeometryControl,
    cancel: Option<&AtomicBool>,
) -> Result<PinnedImportPreview, TextureImportError> {
    check_cancel(cancel)?;
    let job_id = NEXT_IMPORT_JOB_ID.fetch_add(1, Ordering::Relaxed);
    let starting_generation = control.texture_pack().overrides_generation();
    let observations = control.tile_observations_snapshot();
    let observation_revision = observations.revision;
    let archive_sha256 = inspected.archive.archive_sha256();

    let mut rows = Vec::new();
    let mut ignored_hints = Vec::new();
    let mut total_expanded_bytes = 0u64;

    for unsup in &inspected.unsupported_entries {
        check_cancel(cancel)?;
        rows.push(ImportPreviewRow {
            row_id: rows.len(),
            source_path: unsup.path.clone(),
            member_index: None,
            status: ImportRowStatus::Unsupported {
                reason: format!("{}: {}", unsup.kind.label(), unsup.reason),
            },
            coalesced_duplicates: 0,
            selected: false,
        });
    }

    if !inspected.inspection_only {
        let mut asset_map: BTreeMap<String, usize> = BTreeMap::new();
        let mut sorted_rel_paths = Vec::with_capacity(inspected.png_assets.len());
        for asset in &inspected.png_assets {
            asset_map.insert(asset.path.clone(), asset.member_index);
            sorted_rel_paths.push(asset.path.clone());
        }
        sorted_rel_paths.sort();

        if let Some((rt64_idx, _)) = inspected.rt64_json_member {
            check_cancel(cancel)?;
            let json_bytes = inspected
                .archive
                .read_member_bytes(rt64_idx, MAX_MAPPING_JSON_BYTES)
                .map_err(|e| TextureImportError::Blocked(e.to_string()))?;
            match parse_rt64_json(&json_bytes) {
                Ok(db) => {
                    ignored_hints.extend(db.ignored_hints.clone());
                    let file_index = PackFileIndex::build(&sorted_rel_paths);
                    evaluate_rt64_database(
                        &db,
                        &file_index,
                        rom_sha,
                        &observations,
                        cancel,
                        &mut total_expanded_bytes,
                        &mut rows,
                        |rel| {
                            let idx = *asset_map
                                .get(rel)
                                .ok_or_else(|| format!("missing archive member {rel:?}"))?;
                            let bytes = inspected
                                .archive
                                .read_member_bytes(idx, MAX_OVERRIDE_FILE_BYTES as usize)
                                .map_err(|e| e.to_string())?;
                            Ok((Some(idx), bytes))
                        },
                    )?;
                }
                Err(err) => {
                    let status = match &err {
                        super::rt64::Rt64ParseError::Unsupported(_) => {
                            ImportRowStatus::Unsupported {
                                reason: err.to_string(),
                            }
                        }
                        _ => ImportRowStatus::SyntacticInvalid {
                            reason: err.to_string(),
                        },
                    };
                    rows.push(ImportPreviewRow {
                        row_id: rows.len(),
                        source_path: "rt64.json".into(),
                        member_index: Some(rt64_idx),
                        status,
                        coalesced_duplicates: 0,
                        selected: false,
                    });
                }
            }
        } else {
            for asset in &inspected.png_assets {
                check_cancel(cancel)?;
                let bytes = inspected
                    .archive
                    .read_member_bytes(asset.member_index, MAX_OVERRIDE_FILE_BYTES as usize)
                    .map_err(|e| TextureImportError::Blocked(e.to_string()))?;
                let file_name = asset.path.rsplit('/').next().unwrap_or(asset.path.as_str());
                let status = classify_standalone_png(
                    file_name,
                    &bytes,
                    rom_sha,
                    &observations,
                    &mut total_expanded_bytes,
                );
                let selected = status.is_importable();
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: asset.path.clone(),
                    member_index: Some(asset.member_index),
                    status,
                    coalesced_duplicates: 0,
                    selected,
                });
            }
        }
    }

    Ok(finalize_preview(
        job_id,
        rom_sha.clone(),
        starting_generation,
        observation_revision,
        source_label.clone(),
        PinnedImportSource::NrmArchive {
            path,
            label: source_label,
            archive_sha256,
        },
        Some(inspected.manifest),
        inspected.thumbnail,
        inspected.inspection_only,
        inspected.inspection_only_reason,
        rows,
        ignored_hints,
    ))
}

/// Preview an explicit user-selected original fn64 dump paired with an explicit
/// replacement PNG. Recomputes `K` via `TextureHash::from_decoded`, requires
/// current `D`'s observed full digest & geometry, binds to exact asset SHAs,
/// and labels the row **manual** (never reused automatically).
pub fn preview_manual_pair_import(
    dump_path: &Path,
    replacement_path: &Path,
    rom_sha: &RomSha256,
    control: &PresentationGeometryControl,
    cancel: Option<&AtomicBool>,
) -> Result<PinnedImportPreview, TextureImportError> {
    check_cancel(cancel)?;
    let job_id = NEXT_IMPORT_JOB_ID.fetch_add(1, Ordering::Relaxed);
    let starting_generation = control.texture_pack().overrides_generation();
    let observations = control.tile_observations_snapshot();
    let observation_revision = observations.revision;

    let dump_bytes = read_regular_file_bounded(dump_path, MAX_OVERRIDE_FILE_BYTES)
        .map_err(TextureImportError::Blocked)?;
    let repl_bytes = read_regular_file_bounded(replacement_path, MAX_OVERRIDE_FILE_BYTES)
        .map_err(TextureImportError::Blocked)?;
    let dump_sha256 = sha256_bytes(&dump_bytes);
    let replacement_sha256 = sha256_bytes(&repl_bytes);

    let dump_decoded = decode_png_strict(&dump_bytes).map_err(|reason| {
        TextureImportError::Blocked(format!("original dump PNG invalid: {reason}"))
    })?;
    let repl_decoded = decode_png_strict(&repl_bytes).map_err(|reason| {
        TextureImportError::Blocked(format!("replacement PNG invalid: {reason}"))
    })?;

    let target_key = TextureHash::from_decoded(&dump_decoded);
    let full_source_digest = TextureHash::full_sha256_from_decoded(&dump_decoded);
    let expected_original = ObservedOriginalTile {
        key: target_key,
        full_source_digest,
        width: dump_decoded.width(),
        height: dump_decoded.height(),
    };

    let status = match observations.lookup_observed_key(rom_sha, target_key) {
        None => ImportRowStatus::Unmatched {
            reason: format!(
                "original dump {target_key} was not observed for active ROM D; forged or unobserved dumps are refused"
            ),
        },
        Some(observed_set) if observed_set.len() > 1 => ImportRowStatus::Ambiguous {
            reason: format!(
                "truncated-key collision: multiple distinct originals observed for {target_key}"
            ),
        },
        Some(observed_set) => {
            let observed = observed_set.iter().next().unwrap();
            if *observed == expected_original {
                ImportRowStatus::Manual {
                    target_key,
                    full_source_digest,
                    source_width: dump_decoded.width(),
                    source_height: dump_decoded.height(),
                    replacement_sha256,
                    replacement_width: repl_decoded.width(),
                    replacement_height: repl_decoded.height(),
                    dump_sha256,
                }
            } else {
                ImportRowStatus::Unmatched {
                    reason: format!(
                        "original dump full digest or geometry ({}x{}) does not match observed tile ({}x{}) for active ROM D",
                        dump_decoded.width(),
                        dump_decoded.height(),
                        observed.width,
                        observed.height
                    ),
                }
            }
        }
    };

    let selected = status.is_importable();
    let row = ImportPreviewRow {
        row_id: 0,
        source_path: replacement_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("replacement.png")
            .to_owned(),
        member_index: None,
        status,
        coalesced_duplicates: 0,
        selected,
    };

    Ok(finalize_preview(
        job_id,
        rom_sha.clone(),
        starting_generation,
        observation_revision,
        format!("Manual pair: {}", replacement_path.display()),
        PinnedImportSource::ManualPair {
            dump_path: dump_path.to_path_buf(),
            dump_sha256,
            replacement_path: replacement_path.to_path_buf(),
            replacement_sha256,
        },
        None,
        None,
        false,
        None,
        vec![row],
        Vec::new(),
    ))
}

#[derive(Clone)]
enum MemoizedAsset {
    Valid {
        member_index: Option<usize>,
        sha256: [u8; 32],
        width: u32,
        height: u32,
    },
    Failed {
        member_index: Option<usize>,
        status: ImportRowStatus,
    },
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_rt64_database(
    db: &super::rt64::Rt64Database,
    file_index: &PackFileIndex,
    rom_sha: &RomSha256,
    observations: &TileObservationSnapshot,
    cancel: Option<&AtomicBool>,
    total_expanded_bytes: &mut u64,
    rows: &mut Vec<ImportPreviewRow>,
    mut read_asset: impl FnMut(&str) -> Result<(Option<usize>, Vec<u8>), String>,
) -> Result<(), TextureImportError> {
    let auto_valid = observations.is_valid_for_automatic_matching(rom_sha);
    let invalidation_msg = observations.invalidated.as_ref().map(|inv| inv.description());
    // Memoize per resolved asset path so repeated rows referencing the same
    // file inflate, decode, hash, and charge the 512 MiB expanded-pixel cap ONCE.
    let mut asset_cache: HashMap<String, MemoizedAsset> = HashMap::new();

    for row in &db.textures {
        check_cancel(cancel)?;
        let label_fallback = row
            .raw_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| row.rt64_hash.clone())
            .or_else(|| row.rice_id.as_ref().map(|r| r.canonical_string()))
            .unwrap_or_else(|| format!("rt64.json#{}", row.row_index));

        if let Some(err) = &row.row_error {
            let status = match err {
                Rt64RowParseError::SyntacticInvalid(reason) => ImportRowStatus::SyntacticInvalid {
                    reason: reason.clone(),
                },
                Rt64RowParseError::Unsupported(reason) => ImportRowStatus::Unsupported {
                    reason: reason.clone(),
                },
            };
            rows.push(ImportPreviewRow {
                row_id: rows.len(),
                source_path: label_fallback,
                member_index: None,
                status,
                coalesced_duplicates: 0,
                selected: false,
            });
            continue;
        }

        let resolved_path = match resolve_rt64_row_path(db, row, file_index) {
            ResolvedAssetPath::Matched(p) => p,
            ResolvedAssetPath::Unmatched(reason) => {
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: label_fallback,
                    member_index: None,
                    status: ImportRowStatus::Unmatched { reason },
                    coalesced_duplicates: 0,
                    selected: false,
                });
                continue;
            }
            ResolvedAssetPath::Ambiguous(reason) => {
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: label_fallback,
                    member_index: None,
                    status: ImportRowStatus::Ambiguous { reason },
                    coalesced_duplicates: 0,
                    selected: false,
                });
                continue;
            }
            ResolvedAssetPath::Unsupported(reason) => {
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: label_fallback,
                    member_index: None,
                    status: ImportRowStatus::Unsupported { reason },
                    coalesced_duplicates: 0,
                    selected: false,
                });
                continue;
            }
            ResolvedAssetPath::Unsafe(reason) => {
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: label_fallback,
                    member_index: None,
                    status: ImportRowStatus::Unsafe { reason },
                    coalesced_duplicates: 0,
                    selected: false,
                });
                continue;
            }
        };

        if let Err(reason) = db.check_shift_supported(row, Some(&resolved_path)) {
            rows.push(ImportPreviewRow {
                row_id: rows.len(),
                source_path: resolved_path,
                member_index: None,
                status: ImportRowStatus::Unsupported { reason },
                coalesced_duplicates: 0,
                selected: false,
            });
            continue;
        }

        if let Some(rice_id) = &row.rice_id {
            if rice_id.is_ci_missing_palette() {
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: resolved_path,
                    member_index: None,
                    status: ImportRowStatus::Unsupported {
                        reason: format!(
                            "CI Rice identifier {} is missing required palette token",
                            rice_id.canonical_string()
                        ),
                    },
                    coalesced_duplicates: 0,
                    selected: false,
                });
                continue;
            }
        }

        if !auto_valid {
            rows.push(ImportPreviewRow {
                row_id: rows.len(),
                source_path: resolved_path,
                member_index: None,
                status: ImportRowStatus::Unmatched {
                    reason: invalidation_msg.clone().unwrap_or_else(|| {
                        "automatic matching unavailable: no valid observations for active ROM D"
                            .into()
                    }),
                },
                coalesced_duplicates: 0,
                selected: false,
            });
            continue;
        }

        // Strict zero-guess join scoped to D across RT64 v5 and optional local
        // Rice observations. Conflicting RT64 vs Rice evidence -> Ambiguous!
        let rt64_candidates: Option<&BTreeSet<ObservedOriginalTile>> =
            row.rt64_hash.as_deref().and_then(|h| {
                observations.lookup_foreign(
                    rom_sha,
                    ForeignHashAlgorithm::Rt64,
                    RT64_V5_HASH_VERSION,
                    h,
                )
            });
        let rice_candidates: Option<(u32, &BTreeSet<ObservedOriginalTile>)> =
            row.rice_id.as_ref().and_then(|r| {
                let canon = r.canonical_string();
                observations
                    .foreign_to_originals
                    .iter()
                    .find(|(k, _)| {
                        k.rom_sha == *rom_sha
                            && k.algorithm == ForeignHashAlgorithm::Rice
                            && k.foreign_id == canon
                    })
                    .map(|(k, set)| (k.version, set))
            });

        let join_outcome: Result<(ObservedOriginalTile, ProofKind), ImportRowStatus> =
            match (row.rt64_hash.as_deref(), rt64_candidates, row.rice_id.as_ref(), rice_candidates) {
                (Some(rt64_h), Some(rt64_set), Some(rice_id), Some((_, rice_set))) => {
                    if rt64_set.len() > 1 || rice_set.len() > 1 {
                        Err(ImportRowStatus::Ambiguous {
                            reason: format!(
                                "multiple observed originals for rt64={rt64_h} / rice={}",
                                rice_id.canonical_string()
                            ),
                        })
                    } else {
                        let a = *rt64_set.iter().next().unwrap();
                        let b = *rice_set.iter().next().unwrap();
                        if a != b {
                            Err(ImportRowStatus::Ambiguous {
                                reason: format!(
                                    "conflicting RT64 ({}) and Rice ({}) observation evidence",
                                    a.key, b.key
                                ),
                            })
                        } else {
                            Ok((
                                a,
                                ProofKind::Rt64V5WithRiceLocator {
                                    rt64_hash: rt64_h.to_owned(),
                                    rice_id: rice_id.canonical_string(),
                                },
                            ))
                        }
                    }
                }
                (Some(rt64_h), Some(rt64_set), maybe_rice, None) => {
                    if rt64_set.len() > 1 {
                        Err(ImportRowStatus::Ambiguous {
                            reason: format!(
                                "multiple distinct originals observed for RT64 v5 hash {rt64_h}"
                            ),
                        })
                    } else {
                        let orig = *rt64_set.iter().next().unwrap();
                        let proof = match maybe_rice {
                            Some(rice_id) => ProofKind::Rt64V5WithRiceLocator {
                                rt64_hash: rt64_h.to_owned(),
                                rice_id: rice_id.canonical_string(),
                            },
                            None => ProofKind::Rt64V5Observed {
                                rt64_hash: rt64_h.to_owned(),
                            },
                        };
                        Ok((orig, proof))
                    }
                }
                (None, None, Some(rice_id), Some((ver, rice_set))) => {
                    if rice_set.len() > 1 {
                        Err(ImportRowStatus::Ambiguous {
                            reason: format!(
                                "multiple distinct originals observed for Rice {}",
                                rice_id.canonical_string()
                            ),
                        })
                    } else {
                        let orig = *rice_set.iter().next().unwrap();
                        Ok((
                            orig,
                            ProofKind::LocalRiceObserved {
                                rice_id: rice_id.canonical_string(),
                                version: ver,
                            },
                        ))
                    }
                }
                (Some(_), None, Some(rice_id), Some(_)) => Err(ImportRowStatus::Ambiguous {
                    reason: format!(
                        "unobserved RT64 key alongside observed Rice {} cannot confirm agreement",
                        rice_id.canonical_string()
                    ),
                }),
                _ => Err(ImportRowStatus::Unmatched {
                    reason: "no matching original tile observation for active ROM D".into(),
                }),
            };

        let (observed, proof_kind) = match join_outcome {
            Ok(v) => v,
            Err(status) => {
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: resolved_path,
                    member_index: None,
                    status,
                    coalesced_duplicates: 0,
                    selected: false,
                });
                continue;
            }
        };

        // Check truncated-key collision across all observed tiles for K under D!
        if let Some(by_key) = observations.lookup_observed_key(rom_sha, observed.key) {
            if by_key.len() > 1 {
                rows.push(ImportPreviewRow {
                    row_id: rows.len(),
                    source_path: resolved_path,
                    member_index: None,
                    status: ImportRowStatus::Ambiguous {
                        reason: format!(
                            "truncated-key collision: multiple distinct source digests map to {}",
                            observed.key
                        ),
                    },
                    coalesced_duplicates: 0,
                    selected: false,
                });
                continue;
            }
        }

        let cached = if let Some(entry) = asset_cache.get(&resolved_path) {
            entry.clone()
        } else {
            let entry = match read_asset(&resolved_path) {
                Ok((member_index, bytes)) => match validate_replacement_asset(
                    &resolved_path,
                    &bytes,
                    total_expanded_bytes,
                ) {
                    Ok((sha256, width, height)) => MemoizedAsset::Valid {
                        member_index,
                        sha256,
                        width,
                        height,
                    },
                    Err(status) => MemoizedAsset::Failed {
                        member_index,
                        status,
                    },
                },
                Err(reason) => MemoizedAsset::Failed {
                    member_index: None,
                    status: ImportRowStatus::Unsafe { reason },
                },
            };
            asset_cache.insert(resolved_path.clone(), entry.clone());
            entry
        };

        let (member_index, status) = match cached {
            MemoizedAsset::Valid {
                member_index,
                sha256,
                width,
                height,
            } => (
                member_index,
                ImportRowStatus::Proven {
                    target_key: observed.key,
                    full_source_digest: Some(observed.full_source_digest),
                    source_width: Some(observed.width),
                    source_height: Some(observed.height),
                    replacement_sha256: sha256,
                    replacement_width: width,
                    replacement_height: height,
                    proof_kind,
                },
            ),
            MemoizedAsset::Failed {
                member_index,
                status,
            } => (member_index, status),
        };
        let selected = status.is_importable();
        rows.push(ImportPreviewRow {
            row_id: rows.len(),
            source_path: resolved_path,
            member_index,
            status,
            coalesced_duplicates: 0,
            selected,
        });
    }
    Ok(())
}

fn classify_standalone_png(
    file_name: &str,
    bytes: &[u8],
    rom_sha: &RomSha256,
    observations: &TileObservationSnapshot,
    total_expanded_bytes: &mut u64,
) -> ImportRowStatus {
    // 1. Native F1 `<32-lower-hex>.png`
    if let Some(stem) = file_name.strip_suffix(".png") {
        if let Ok(key) = TextureHash::from_str(stem) {
            let (repl_sha, w, h) = match validate_replacement_png(bytes, total_expanded_bytes) {
                Ok(v) => v,
                Err(status) => return status,
            };
            if let Some(observed_set) = observations.lookup_observed_key(rom_sha, key) {
                if observed_set.len() > 1 {
                    return ImportRowStatus::Ambiguous {
                        reason: format!(
                            "truncated-key collision: multiple distinct originals observed for {key}"
                        ),
                    };
                }
                let orig = observed_set.iter().next().unwrap();
                return ImportRowStatus::Proven {
                    target_key: key,
                    full_source_digest: Some(orig.full_source_digest),
                    source_width: Some(orig.width),
                    source_height: Some(orig.height),
                    replacement_sha256: repl_sha,
                    replacement_width: w,
                    replacement_height: h,
                    proof_kind: ProofKind::NativeKeyObserved,
                };
            }
            return ImportRowStatus::Proven {
                target_key: key,
                full_source_digest: None,
                source_width: None,
                source_height: None,
                replacement_sha256: repl_sha,
                replacement_width: w,
                replacement_height: h,
                proof_kind: ProofKind::NativeKeyUnverified,
            };
        }
    }

    // 2. Narrow Rice PNG filename
    if looks_like_rice_png(file_name) {
        let parsed = match parse_rice_png_filename(file_name) {
            Ok(p) => p,
            Err(super::rice::RiceParseError::UnsupportedVariant { detail }) => {
                return ImportRowStatus::Unsupported { reason: detail };
            }
            Err(super::rice::RiceParseError::InvalidGrammar { detail }) => {
                return ImportRowStatus::SyntacticInvalid { reason: detail };
            }
        };
        if parsed.id.is_ci_missing_palette() {
            return ImportRowStatus::Unsupported {
                reason: "CI Rice PNG lacks required palette token".into(),
            };
        }
        if !observations.is_valid_for_automatic_matching(rom_sha) {
            return ImportRowStatus::Unmatched {
                reason: "naked Rice PNG has no valid local observation evidence for active ROM D"
                    .into(),
            };
        }
        let canon = parsed.id.canonical_string();
        let found: Vec<(u32, &BTreeSet<ObservedOriginalTile>)> = observations
            .foreign_to_originals
            .iter()
            .filter(|(k, _)| {
                k.rom_sha == *rom_sha
                    && k.algorithm == ForeignHashAlgorithm::Rice
                    && k.foreign_id == canon
            })
            .map(|(k, set)| (k.version, set))
            .collect();
        if found.is_empty() {
            return ImportRowStatus::Unmatched {
                reason: "naked Rice PNG without RT64 database or local observation evidence".into(),
            };
        }
        let mut all_originals = BTreeSet::new();
        let mut version = 0;
        for (v, set) in found {
            version = v;
            for orig in set {
                all_originals.insert(*orig);
            }
        }
        if all_originals.len() > 1 {
            return ImportRowStatus::Ambiguous {
                reason: format!("multiple distinct originals observed for Rice {canon}"),
            };
        }
        let orig = *all_originals.iter().next().unwrap();
        let (repl_sha, w, h) = match validate_replacement_png(bytes, total_expanded_bytes) {
            Ok(v) => v,
            Err(status) => return status,
        };
        return ImportRowStatus::Proven {
            target_key: orig.key,
            full_source_digest: Some(orig.full_source_digest),
            source_width: Some(orig.width),
            source_height: Some(orig.height),
            replacement_sha256: repl_sha,
            replacement_width: w,
            replacement_height: h,
            proof_kind: ProofKind::LocalRiceObserved {
                rice_id: canon,
                version,
            },
        };
    }

    // 3. Any other PNG (arbitrary filename, similar name, 32-hex substring):
    // NEVER hash replacement pixels or guess from filenames!
    ImportRowStatus::Unmatched {
        reason: "no source proof (never hashes replacement pixels or guesses from filenames)".into(),
    }
}

fn is_ktx2_path(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("ktx2"))
}

fn validate_replacement_asset(
    path: &str,
    bytes: &[u8],
    total_expanded_bytes: &mut u64,
) -> Result<([u8; 32], u32, u32), ImportRowStatus> {
    if is_ktx2_path(path) {
        let decoded = decode_ktx2(bytes).map_err(|reason| ImportRowStatus::SyntacticInvalid {
            reason: format!("invalid KTX2: {reason}"),
        })?;
        let expanded = expanded_rgba8_with_mips_bytes(decoded.width(), decoded.height())
            .ok_or_else(|| ImportRowStatus::SyntacticInvalid {
                reason: "KTX2 dimensions overflow pixel budget".into(),
            })?;
        let next_total = total_expanded_bytes.saturating_add(expanded);
        if next_total > MAX_AGGREGATE_EXPANDED_PIXEL_BYTES {
            return Err(ImportRowStatus::Unsafe {
                reason: format!(
                    "aggregate expanded pixel bytes with mipmaps exceed {MAX_AGGREGATE_EXPANDED_PIXEL_BYTES}-byte cap"
                ),
            });
        }
        *total_expanded_bytes = next_total;
        Ok((sha256_bytes(bytes), decoded.width(), decoded.height()))
    } else {
        validate_replacement_png(bytes, total_expanded_bytes)
    }
}

fn validate_replacement_png(
    bytes: &[u8],
    total_expanded_bytes: &mut u64,
) -> Result<([u8; 32], u32, u32), ImportRowStatus> {
    let (_w, _h, expanded) = preflight_png_strict(bytes).map_err(|reason| {
        ImportRowStatus::SyntacticInvalid {
            reason: format!("invalid PNG: {reason}"),
        }
    })?;
    let next_total = total_expanded_bytes.saturating_add(expanded);
    if next_total > MAX_AGGREGATE_EXPANDED_PIXEL_BYTES {
        return Err(ImportRowStatus::Unsafe {
            reason: format!(
                "aggregate expanded pixel bytes with mipmaps exceed {MAX_AGGREGATE_EXPANDED_PIXEL_BYTES}-byte cap"
            ),
        });
    }
    let decoded = decode_png_strict(bytes).map_err(|reason| ImportRowStatus::SyntacticInvalid {
        reason: format!("PNG decode failed: {reason}"),
    })?;
    *total_expanded_bytes = next_total;
    Ok((sha256_bytes(bytes), decoded.width(), decoded.height()))
}

#[allow(clippy::too_many_arguments)]
fn finalize_preview(
    job_id: u64,
    rom_sha: RomSha256,
    starting_generation: u64,
    observation_revision: u64,
    source_label: String,
    source: PinnedImportSource,
    nrm_manifest: Option<NrmManifestMetadata>,
    nrm_thumbnail: Option<NrmThumbnailInfo>,
    inspection_only: bool,
    inspection_only_reason: Option<String>,
    mut rows: Vec<ImportPreviewRow>,
    ignored_hints: Vec<String>,
) -> PinnedImportPreview {
    // Coalesce byte-identical duplicates ONLY with identical validated mapping;
    // mark conflicting replacements for the same target K as Ambiguous (never last-wins!).
    let mut by_key: BTreeMap<TextureHash, Vec<usize>> = BTreeMap::new();
    for (idx, row) in rows.iter().enumerate() {
        if let Some(k) = row.status.target_key() {
            by_key.entry(k).or_default().push(idx);
        }
    }
    let mut drop_indices: HashSet<usize> = HashSet::new();
    for (key, indices) in by_key {
        if indices.len() <= 1 {
            continue;
        }
        let first_status = &rows[indices[0]].status;
        let all_identical = indices[1..].iter().all(|&i| &rows[i].status == first_status);
        if all_identical {
            rows[indices[0]].coalesced_duplicates += indices.len() - 1;
            for &dup in &indices[1..] {
                drop_indices.insert(dup);
            }
        } else {
            let paths: Vec<String> = indices.iter().map(|&i| rows[i].source_path.clone()).collect();
            let reason = format!(
                "multiple conflicting replacements target {key}: {} (never last-wins)",
                paths.join(", ")
            );
            for &i in &indices {
                rows[i].status = ImportRowStatus::Ambiguous {
                    reason: reason.clone(),
                };
                rows[i].selected = false;
            }
        }
    }

    if !drop_indices.is_empty() {
        let mut kept = Vec::with_capacity(rows.len() - drop_indices.len());
        for (i, mut row) in rows.into_iter().enumerate() {
            if !drop_indices.contains(&i) {
                row.row_id = kept.len();
                kept.push(row);
            }
        }
        rows = kept;
    }

    if inspection_only {
        for row in &mut rows {
            row.selected = false;
        }
    }

    let mut counts = ImportStatusCounts::default();
    let mut uses_automatic_proof = false;
    for row in &rows {
        counts.coalesced_duplicates += row.coalesced_duplicates;
        match &row.status {
            ImportRowStatus::Proven { proof_kind, .. } => {
                counts.proven += 1;
                match proof_kind {
                    ProofKind::NativeKeyObserved => counts.observed_native += 1,
                    ProofKind::NativeKeyUnverified => counts.unverified_native += 1,
                    ProofKind::Rt64V5Observed { .. }
                    | ProofKind::Rt64V5WithRiceLocator { .. }
                    | ProofKind::LocalRiceObserved { .. } => {
                        uses_automatic_proof = true;
                    }
                }
            }
            ImportRowStatus::Manual { .. } => counts.manual += 1,
            ImportRowStatus::Unmatched { .. } => counts.unmatched += 1,
            ImportRowStatus::Ambiguous { .. } => counts.ambiguous += 1,
            ImportRowStatus::Unsupported { .. } => counts.unsupported += 1,
            ImportRowStatus::SyntacticInvalid { .. } => counts.syntactic_invalid += 1,
            ImportRowStatus::Unsafe { .. } => counts.unsafe_count += 1,
        }
    }

    let has_blocking_unsafe_or_malformed =
        counts.unsafe_count > 0 || counts.syntactic_invalid > 0;
    let requires_subset_approval =
        !inspection_only && (counts.unmatched > 0 || counts.unsupported > 0 || counts.ambiguous > 0);

    PinnedImportPreview {
        job_id,
        rom_sha,
        starting_generation,
        observation_revision,
        source_label,
        source,
        nrm_manifest,
        nrm_thumbnail,
        inspection_only,
        inspection_only_reason,
        rows,
        counts,
        ignored_hints,
        has_blocking_unsafe_or_malformed,
        requires_subset_approval,
        uses_automatic_proof,
    }
}

/// Stage and verify an approved preview off the UI thread without mutating
/// renderer state: re-reads & verifies all pinned digests, re-encodes fresh
/// RGBA8 PNGs as `<K>.png` into `<textures-root>/<D>/imports/<tree-hash>/`,
/// restages with `allow_missing = false`, and verifies every staged entry's
/// SHA-256 against the exported tree before handing [`StagedImportCommit`]
/// back to the UI owner for atomic commit in `poll()`.
pub fn stage_import_preview(
    pinned: &PinnedImportPreview,
    subset_approved: bool,
    textures_root: &Path,
    control: &PresentationGeometryControl,
    cancel: Option<&AtomicBool>,
) -> Result<StagedImportCommit, TextureImportError> {
    check_cancel(cancel)?;
    if let Some(reason) =
        pinned.confirm_blocked_reason(subset_approved, control.texture_hot_replacement_pinned())
    {
        return Err(TextureImportError::Blocked(reason));
    }

    // Re-check pinned D, starting F1 generation, and observation revision.
    let active_rom = control.texture_pack().rom_sha();
    if active_rom.as_ref() != Some(&pinned.rom_sha) {
        return Err(TextureImportError::StalePin(
            "active ROM digest D changed after preview".into(),
        ));
    }
    let active_gen = control.texture_pack().overrides_generation();
    if active_gen != pinned.starting_generation {
        return Err(TextureImportError::StalePin(format!(
            "active texture pack generation changed ({} -> {})",
            pinned.starting_generation, active_gen
        )));
    }
    let obs_snap = control.tile_observations_snapshot();
    if obs_snap.revision != pinned.observation_revision {
        return Err(TextureImportError::StalePin(format!(
            "tile observation revision changed ({} -> {})",
            pinned.observation_revision, obs_snap.revision
        )));
    }
    if pinned.uses_automatic_proof && !obs_snap.is_valid_for_automatic_matching(&pinned.rom_sha) {
        return Err(TextureImportError::StalePin(
            "tile observations were invalidated before confirm".into(),
        ));
    }

    let selected_rows: Vec<&ImportPreviewRow> = pinned
        .rows
        .iter()
        .filter(|r| r.selected && r.status.is_importable())
        .collect();
    if selected_rows.is_empty() {
        return Err(TextureImportError::Blocked(
            "no proven or manual rows selected for import".into(),
        ));
    }

    // Re-read every selected source under the same bounds & verify pinned SHAs!
    let mut fresh_outputs: Vec<(TextureHash, String, Vec<u8>, [u8; 32])> =
        Vec::with_capacity(selected_rows.len());
    let mut expected_keys = HashSet::with_capacity(selected_rows.len());
    let mut total_expanded = 0u64;

    match &pinned.source {
        PinnedImportSource::Directory {
            root,
            rt64_json_sha256,
        } => {
            let canonical_root = fs::canonicalize(root).map_err(|source| TextureImportError::Io {
                path: root.clone(),
                source,
            })?;
            if let Some(expected_json_sha) = rt64_json_sha256 {
                let json_bytes = read_confined_file_bounded(
                    root,
                    &canonical_root,
                    "rt64.json",
                    MAX_MAPPING_JSON_BYTES as u64,
                )
                .map_err(TextureImportError::SourceChanged)?;
                if sha256_bytes(&json_bytes) != *expected_json_sha {
                    return Err(TextureImportError::SourceChanged(
                        "rt64.json changed between preview and confirmation".into(),
                    ));
                }
            }
            for row in &selected_rows {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(TextureImportError::Pack(TexturePackError::StagingCanceled));
                }
                let expected_sha = row.status.replacement_sha256().unwrap();
                let target_key = row.status.target_key().unwrap();
                let bytes = read_confined_file_bounded(
                    root,
                    &canonical_root,
                    &row.source_path,
                    MAX_OVERRIDE_FILE_BYTES,
                )
                .map_err(TextureImportError::SourceChanged)?;
                if sha256_bytes(&bytes) != expected_sha {
                    return Err(TextureImportError::SourceChanged(format!(
                        "{:?} changed between preview and confirmation",
                        row.source_path
                    )));
                }
                let fresh_png =
                    reencode_fresh_rgba8_png(&row.source_path, &bytes, &mut total_expanded)?;
                let out_sha = sha256_bytes(&fresh_png);
                expected_keys.insert(target_key);
                fresh_outputs.push((target_key, format!("{target_key}.png"), fresh_png, out_sha));
            }
        }
        PinnedImportSource::NrmArchive {
            path,
            archive_sha256,
            ..
        } => {
            let Some(path) = path.as_deref() else {
                return Err(TextureImportError::Blocked(
                    "in-memory .nrm preview cannot be re-read from disk without a file path".into(),
                ));
            };
            let archive = BoundedZipArchive::open_file(path, ZipInspectionLimits::default())
                .map_err(|e| TextureImportError::SourceChanged(e.to_string()))?;
            if archive.archive_sha256() != *archive_sha256 {
                return Err(TextureImportError::SourceChanged(
                    ".nrm archive bytes changed between preview and confirmation".into(),
                ));
            }
            for row in &selected_rows {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(TextureImportError::Pack(TexturePackError::StagingCanceled));
                }
                let expected_sha = row.status.replacement_sha256().unwrap();
                let target_key = row.status.target_key().unwrap();
                let member_idx = row.member_index.ok_or_else(|| {
                    TextureImportError::Blocked("missing archive member index".into())
                })?;
                let bytes = archive
                    .read_member_bytes(member_idx, MAX_OVERRIDE_FILE_BYTES as usize)
                    .map_err(|e| TextureImportError::SourceChanged(e.to_string()))?;
                if sha256_bytes(&bytes) != expected_sha {
                    return Err(TextureImportError::SourceChanged(format!(
                        "archive member {:?} digest changed",
                        row.source_path
                    )));
                }
                let fresh_png =
                    reencode_fresh_rgba8_png(&row.source_path, &bytes, &mut total_expanded)?;
                let out_sha = sha256_bytes(&fresh_png);
                expected_keys.insert(target_key);
                fresh_outputs.push((target_key, format!("{target_key}.png"), fresh_png, out_sha));
            }
        }
        PinnedImportSource::ManualPair {
            dump_path,
            dump_sha256,
            replacement_path,
            replacement_sha256,
        } => {
            let dump_bytes = read_regular_file_bounded(dump_path, MAX_OVERRIDE_FILE_BYTES)
                .map_err(TextureImportError::SourceChanged)?;
            if sha256_bytes(&dump_bytes) != *dump_sha256 {
                return Err(TextureImportError::SourceChanged(
                    "original dump PNG changed between preview and confirmation".into(),
                ));
            }
            let repl_bytes = read_regular_file_bounded(replacement_path, MAX_OVERRIDE_FILE_BYTES)
                .map_err(TextureImportError::SourceChanged)?;
            if sha256_bytes(&repl_bytes) != *replacement_sha256 {
                return Err(TextureImportError::SourceChanged(
                    "replacement PNG changed between preview and confirmation".into(),
                ));
            }
            let row = selected_rows[0];
            let target_key = row.status.target_key().unwrap();
            let fresh_png = reencode_fresh_rgba8_png("manual.png", &repl_bytes, &mut total_expanded)?;
            let out_sha = sha256_bytes(&fresh_png);
            expected_keys.insert(target_key);
            fresh_outputs.push((target_key, format!("{target_key}.png"), fresh_png, out_sha));
        }
    }

    fresh_outputs.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
    let tree_entries: Vec<(String, u64, [u8; 32])> = fresh_outputs
        .iter()
        .map(|(_, name, bytes, sha)| (name.clone(), bytes.len() as u64, *sha))
        .collect();
    let tree_sha256 = compute_pack_tree_sha256(&tree_entries);

    let imports_root = rom_textures_dir(textures_root, &pinned.rom_sha).join("imports");
    let final_dir = imports_root.join(&tree_sha256);

    if final_dir.exists() {
        verify_existing_tree(&final_dir, &tree_entries)?;
    } else {
        fs::create_dir_all(&imports_root).map_err(|source| TextureImportError::Io {
            path: imports_root.clone(),
            source,
        })?;
        let seq = NEXT_STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let staging_dir = imports_root.join(format!(
            ".staging-{}-{seq}-{}",
            std::process::id(),
            pinned.job_id
        ));
        fs::create_dir(&staging_dir).map_err(|source| TextureImportError::Io {
            path: staging_dir.clone(),
            source,
        })?;

        let write_result = (|| -> Result<(), TextureImportError> {
            for (_, file_name, png_bytes, _) in &fresh_outputs {
                let dst = staging_dir.join(file_name);
                let mut f = File::create(&dst).map_err(|source| TextureImportError::Io {
                    path: dst.clone(),
                    source,
                })?;
                f.write_all(png_bytes)
                    .and_then(|()| f.sync_all())
                    .map_err(|source| TextureImportError::Io {
                        path: dst.clone(),
                        source,
                    })?;
            }
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }

        if let Err(err) = fs::rename(&staging_dir, &final_dir) {
            let _ = fs::remove_dir_all(&staging_dir);
            if final_dir.exists() {
                verify_existing_tree(&final_dir, &tree_entries)?;
            } else {
                return Err(TextureImportError::Io {
                    path: final_dir,
                    source: err,
                });
            }
        }
    }

    // Restage from final paths via F1 (`allow_missing = false`) so F1 retains
    // final paths and pins verified SHA-256 digests on every entry.
    let staged = control.stage_texture_pack_dir(&final_dir, cancel, false)?;
    let staged_report = staged.report();
    if !staged_report.invalid.is_empty() || !staged_report.conflicts.is_empty() {
        return Err(TextureImportError::Blocked(
            "staged import tree unexpectedly contained invalid files or format conflicts".into(),
        ));
    }
    let expected_sha_by_key: HashMap<TextureHash, [u8; 32]> = fresh_outputs
        .iter()
        .map(|(k, _, _, sha)| (*k, *sha))
        .collect();
    let staged_keys: HashSet<TextureHash> = staged_report.matched.iter().map(|m| m.hash).collect();
    if staged_keys != expected_keys || staged_keys.is_empty() {
        return Err(TextureImportError::Blocked(
            "staged import tree keys did not match approved selection".into(),
        ));
    }
    // Verify-to-stage digest check: every staged file's SHA-256 must match the
    // exact exported tree entry digest before committing.
    for matched in &staged_report.matched {
        let expected_sha = expected_sha_by_key.get(&matched.hash).copied();
        if matched.file_sha256 != expected_sha {
            return Err(TextureImportError::SourceChanged(format!(
                "staged file {:?} SHA-256 did not match exported tree digest",
                matched.file_name
            )));
        }
    }

    Ok(StagedImportCommit {
        staged,
        pack_dir: final_dir,
        tree_sha256,
        expected_generation: pinned.starting_generation,
    })
}

/// Commit a [`StagedImportCommit`] on the UI owner thread with a
/// generation-checked atomic swap.
pub fn commit_staged_import(
    prepared: StagedImportCommit,
    control: &PresentationGeometryControl,
    cancel: Option<&AtomicBool>,
) -> Result<CommittedImport, TextureImportError> {
    let report = control.commit_staged_texture_pack_if_generation(
        prepared.staged,
        prepared.expected_generation,
        cancel,
    )?;
    Ok(CommittedImport {
        pack_dir: prepared.pack_dir,
        tree_sha256: prepared.tree_sha256,
        report,
    })
}

/// Combined stage-and-commit helper used by direct unit tests.
#[cfg(test)]
pub fn confirm_import_preview(
    pinned: &PinnedImportPreview,
    subset_approved: bool,
    textures_root: &Path,
    control: &PresentationGeometryControl,
    cancel: Option<&AtomicBool>,
    before_swap_hook: Option<&dyn Fn()>,
) -> Result<CommittedImport, TextureImportError> {
    let prepared = stage_import_preview(pinned, subset_approved, textures_root, control, cancel)?;
    if let Some(hook) = before_swap_hook {
        hook();
    }
    commit_staged_import(prepared, control, cancel)
}

fn reencode_fresh_rgba8_png(
    source_path: &str,
    raw_bytes: &[u8],
    total_expanded: &mut u64,
) -> Result<Vec<u8>, TextureImportError> {
    if is_ktx2_path(source_path) {
        let decoded = decode_ktx2(raw_bytes).map_err(|reason| {
            TextureImportError::Blocked(format!("KTX2 decode failed: {reason}"))
        })?;
        let expanded = expanded_rgba8_with_mips_bytes(decoded.width(), decoded.height())
            .ok_or_else(|| {
                TextureImportError::Blocked("KTX2 dimensions overflow pixel budget".into())
            })?;
        *total_expanded = total_expanded.saturating_add(expanded);
        if *total_expanded > MAX_AGGREGATE_EXPANDED_PIXEL_BYTES {
            return Err(TextureImportError::Blocked(
                "aggregate expanded pixel bytes exceeded 512 MiB cap".into(),
            ));
        }
        let mip0 = decoded.mip_levels().first().ok_or_else(|| {
            TextureImportError::Blocked("KTX2 image has no mip level 0".into())
        })?;
        return encode_rgba8_png(decoded.width(), decoded.height(), mip0)
            .map_err(TextureImportError::Pack);
    }
    let (_w, _h, expanded) = preflight_png_strict(raw_bytes)
        .map_err(|reason| TextureImportError::Blocked(format!("PNG preflight failed: {reason}")))?;
    *total_expanded = total_expanded.saturating_add(expanded);
    if *total_expanded > MAX_AGGREGATE_EXPANDED_PIXEL_BYTES {
        return Err(TextureImportError::Blocked(
            "aggregate expanded pixel bytes exceeded 512 MiB cap".into(),
        ));
    }
    let decoded = decode_png_strict(raw_bytes)
        .map_err(|reason| TextureImportError::Blocked(format!("PNG decode failed: {reason}")))?;
    encode_rgba8_png(decoded.width(), decoded.height(), decoded.rgba8())
        .map_err(TextureImportError::Pack)
}

fn verify_existing_tree(
    dir: &Path,
    expected: &[(String, u64, [u8; 32])],
) -> Result<(), TextureImportError> {
    let meta = fs::symlink_metadata(dir).map_err(|source| TextureImportError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(TextureImportError::ExistingTreeCorrupt {
            path: dir.to_path_buf(),
            reason: "existing import target is not a regular directory".into(),
        });
    }
    let mut actual_names = Vec::new();
    for entry in fs::read_dir(dir).map_err(|source| TextureImportError::Io {
        path: dir.to_path_buf(),
        source,
    })? {
        let entry = entry.map_err(|source| TextureImportError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        actual_names.push(entry.file_name().to_string_lossy().into_owned());
    }
    actual_names.sort();
    let expected_names: Vec<String> = expected.iter().map(|(n, _, _)| n.clone()).collect();
    if actual_names != expected_names {
        return Err(TextureImportError::ExistingTreeCorrupt {
            path: dir.to_path_buf(),
            reason: "existing import directory file list does not match expected tree".into(),
        });
    }
    for (name, exp_len, exp_sha) in expected {
        let path = dir.join(name);
        let bytes = read_regular_file_bounded(&path, MAX_OVERRIDE_FILE_BYTES).map_err(|reason| {
            TextureImportError::ExistingTreeCorrupt {
                path: path.clone(),
                reason,
            }
        })?;
        if bytes.len() as u64 != *exp_len || sha256_bytes(&bytes) != *exp_sha {
            return Err(TextureImportError::ExistingTreeCorrupt {
                path,
                reason: "existing file digest mismatch".into(),
            });
        }
    }
    Ok(())
}

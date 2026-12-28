//! End-to-end M2 mod profile resolution, validation, approval storage, and
//! post-confirmation child profile materialization.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use fn64_abi::memory_rules::{
    MemoryRule, MemoryRuleAction, MemoryRuleError, MemoryRuleGroup, MAX_RULES_PER_GROUP,
};
use fn64_boot_harness::{CartridgeSaveChip, TvType};
use fn64_render_wgpu::texture_pack::{
    decode_ktx2, decode_png, StagedTexturePack, TextureHash, TextureOverrideFormat,
    TextureOverrideSource, TexturePackError, VerifiedTexturePackEntry, MAX_OVERRIDE_FILE_BYTES,
};
#[cfg(fn64_runtime_rom)]
use fn64_rom_intake::ingest_rom_file;
use fn64_rom_intake::{
    apply_patch_stack, NormalizedRomImage, PatchStackError, PatchStackLimits, PatchStackStep,
    PatchStackStepReceipt, RomIntakeError, MAX_PATCH_BYTES,
};
use fn64_ui::{
    simulation_settings_digest, SettingDecl, SettingKind, SettingScope, SettingStore, SettingValue,
};
use sha2::{Digest, Sha256};

#[cfg(fn64_runtime_rom)]
use super::manifest::load_manifest_file;
use super::manifest::{
    parse_manifest_bytes, read_confined_file_once, resolve_confined_path, ManifestError,
    ModProfileManifest, Permission, ProfileSettingValue, RelPath, MAX_MANIFEST_BYTES,
};
use super::preview::{ModProfilePackagePreview, ModProfilePreview};
use super::receipt::{
    compute_pack_tree_digest, compute_profile_receipt, compute_sim_policy_digest, encode_hex_32,
    recompute_receipt_digest, CanonicalPatchTuple, DerivedRomDigest, PackTreeDigest, PackTreeEntry,
    ProfileReceiptDigest, ProfileSimPolicyDigest, ReceiptInput, ReceiptPackRecord,
    ReceiptPackageRecord, ReceiptPatchRecord, ReceiptRulesRecord, ReceiptSettingRecord,
    SimPolicyInput, SourceRomDigest,
};
use crate::cli::RenderBackendKind;
use crate::memory_rules::{parse_memory_rules_bytes, MemoryRulesFileError, MAX_RULE_FILE_BYTES};
use crate::profile_paths::ProfilePaths;
use crate::save_file::save_path_for_sha;

pub const MAX_PACK_FILES: usize = 4_096;
pub const MAX_PACK_ENCODED_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_PACK_DECODED_BYTES: u64 = 512 * 1024 * 1024;

/// Loud, deterministic errors for M2 mod profile resolution and activation.
#[derive(Debug, thiserror::Error)]
pub enum ModProfileError {
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error("source ROM intake failed: {0}")]
    RomIntake(#[from] RomIntakeError),
    #[error("patch stack failed: {0}")]
    PatchStack(#[from] PatchStackError),
    #[error("derived ROM boot discovery failed: {0}")]
    Discovery(String),
    #[error("package `{package}` setting `{key}`: {detail}")]
    Setting {
        package: String,
        key: String,
        detail: String,
    },
    #[error("package `{package}` memory rules `{path}`: {detail}")]
    MemoryRules {
        package: String,
        path: String,
        detail: String,
    },
    #[error("memory rule writer conflict: `{first_rule}` and `{second_rule}` overlap at physical RDRAM {overlap_start:#010x}..{overlap_end:#010x}")]
    MemoryRuleWriterOverlap {
        first_rule: String,
        second_rule: String,
        overlap_start: u32,
        overlap_end: u32,
    },
    #[error("package `{package}` texture pack `{path}`: {detail}")]
    TexturePack {
        package: String,
        path: String,
        detail: String,
    },
    #[error("mod profile declares a texture pack, which requires the wgpu renderer (active/requested: `{renderer}`)")]
    TexturePackRequiresWgpu { renderer: &'static str },
    #[error("package `{package}` permission mismatch: declared [{declared}], required [{required}]")]
    PermissionMismatch {
        package: String,
        declared: String,
        required: String,
    },
    #[error("mod profile approval required for receipt `{receipt}` before activation")]
    ApprovalRequired { receipt: String },
    #[error("mod profile receipt `{actual}` does not match pinned `--approved-mod-receipt` `{pinned}`")]
    ApprovedReceiptPinMismatch { pinned: String, actual: String },
    #[error("stored approval or receipt file `{path}` is corrupt or modified: {detail}")]
    CorruptStoredArtifact { path: PathBuf, detail: String },
    #[error("mod profile storage I/O error at `{path}`: {source}")]
    StorageIo {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Pure discovery output required from the derived ROM image without invoking
/// any title hooks or touching ABI state.
pub struct DiscoveredDerivedRom {
    pub save_chip: CartridgeSaveChip,
    pub tv_type: TvType,
    pub setting_decls: &'static [SettingDecl],
    #[cfg(fn64_runtime_rom)]
    pub prepared_rom: Option<fn64_session::PreparedRom>,
}

/// Mapping from a rule's original per-file identity/sequence to its merged
/// globally dense sequence number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSequenceMapping {
    pub package_id: String,
    pub file_index: usize,
    pub original_rule_id: String,
    pub original_sequence: u64,
    pub final_rule_id: String,
    pub final_sequence: u64,
}

#[derive(Debug, Clone)]
pub struct ResolvedTextureEntry {
    pub hash: TextureHash,
    pub canonical_filename: String,
    pub format: TextureOverrideFormat,
    pub width: u32,
    pub height: u32,
    pub mip_levels: u32,
    pub file_sha256: [u8; 32],
    pub encoded_bytes: Arc<[u8]>,
}

#[derive(Debug, Clone)]
pub struct ResolvedTexturePack {
    pub tree_sha256: PackTreeDigest,
    pub target_sha256: DerivedRomDigest,
    pub entries: Vec<ResolvedTextureEntry>,
}

impl ResolvedTexturePack {
    /// Content-addressed private directory under the child profile's textures
    /// folder for this verified pack.
    pub fn private_cache_dir(
        &self,
        child_paths: &ProfilePaths,
        derived_sha256: DerivedRomDigest,
    ) -> PathBuf {
        child_paths
            .textures_dir()
            .join(derived_sha256.to_hex())
            .join("packs")
            .join(self.tree_sha256.to_hex())
    }

    /// Materialize the private content-addressed pack copy (revalidating any
    /// existing cached files and failing closed on warm-cache corruption) and
    /// return a [`StagedTexturePack`] bound to immutable verified bytes.
    pub fn materialize_and_stage(
        &self,
        child_paths: &ProfilePaths,
        derived_sha256: DerivedRomDigest,
    ) -> Result<StagedTexturePack, ModProfileError> {
        let cache_dir = self.private_cache_dir(child_paths, derived_sha256);
        fs::create_dir_all(&cache_dir).map_err(|source| ModProfileError::StorageIo {
            path: cache_dir.clone(),
            source,
        })?;

        let expected_names: BTreeSet<&str> = self
            .entries
            .iter()
            .map(|e| e.canonical_filename.as_str())
            .collect();

        // Fail closed if any unexpected file sits inside a warm cache directory.
        let dir_entries = fs::read_dir(&cache_dir).map_err(|source| ModProfileError::StorageIo {
            path: cache_dir.clone(),
            source,
        })?;
        for item in dir_entries {
            let item = item.map_err(|source| ModProfileError::StorageIo {
                path: cache_dir.clone(),
                source,
            })?;
            let name = item.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            if !expected_names.contains(name_str.as_ref()) {
                return Err(ModProfileError::CorruptStoredArtifact {
                    path: item.path(),
                    detail: "unexpected file in content-addressed pack cache".into(),
                });
            }
        }

        let mut staged_entries = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let dst = cache_dir.join(&entry.canonical_filename);
            if dst.try_exists().map_err(|source| ModProfileError::StorageIo {
                path: dst.clone(),
                source,
            })? {
                let existing = read_confined_file_once(
                    &dst,
                    &dst.display().to_string(),
                    MAX_OVERRIDE_FILE_BYTES as usize,
                )
                .map_err(|e| ModProfileError::CorruptStoredArtifact {
                    path: dst.clone(),
                    detail: e.to_string(),
                })?;
                let actual_sha: [u8; 32] = Sha256::digest(&existing).into();
                if actual_sha != entry.file_sha256 || existing.as_slice() != entry.encoded_bytes.as_ref()
                {
                    return Err(ModProfileError::CorruptStoredArtifact {
                        path: dst,
                        detail: "cached texture pack file bytes do not match verified digest"
                            .into(),
                    });
                }
            } else {
                write_file_atomic(&dst, &entry.encoded_bytes, false)?;
            }

            staged_entries.push(VerifiedTexturePackEntry {
                hash: entry.hash,
                file_name: entry.canonical_filename.clone(),
                path: dst,
                format: entry.format,
                width: entry.width,
                height: entry.height,
                mip_levels: entry.mip_levels,
                source: TextureOverrideSource::ImmutableBytes {
                    bytes: Arc::clone(&entry.encoded_bytes),
                    sha256: entry.file_sha256,
                },
            });
        }

        StagedTexturePack::from_verified_entries(cache_dir, staged_entries).map_err(|err| {
            ModProfileError::TexturePack {
                package: "mod-profile".into(),
                path: self.tree_sha256.to_hex(),
                detail: err.to_string(),
            }
        })
    }
}

/// Fully validated, receipt-bound mod profile ready for preview, approval, or
/// child-profile launch.
pub struct ResolvedModProfile {
    pub manifest: ModProfileManifest,
    pub rom_path: PathBuf,
    pub profile_path: PathBuf,
    pub source_sha256: SourceRomDigest,
    pub source_len: usize,
    pub derived_image: NormalizedRomImage,
    pub derived_sha256: DerivedRomDigest,
    pub patch_steps: Vec<PatchStackStepReceipt>,
    pub save_chip: CartridgeSaveChip,
    pub tv_type: TvType,
    pub setting_decls: &'static [SettingDecl],
    pub title_settings_overrides: BTreeMap<String, SettingValue>,
    pub active_title_simulation_digest: [u8; 32],
    pub memory_rules: Option<MemoryRuleGroup>,
    pub active_write_once_sequences: BTreeSet<u64>,
    pub expected_m1_rules_digest: Option<[u8; 32]>,
    pub rule_sequence_map: Vec<RuleSequenceMapping>,
    pub texture_pack: Option<ResolvedTexturePack>,
    pub sim_policy_sha256: ProfileSimPolicyDigest,
    pub receipt_sha256: ProfileReceiptDigest,
    pub canonical_receipt_bytes: Vec<u8>,
    pub child_profile_root: PathBuf,
    pub child_profile_paths: ProfilePaths,
    pub preview: ModProfilePreview,
    #[cfg(fn64_runtime_rom)]
    pub prepared_rom: Option<fn64_session::PreparedRom>,
}

impl ResolvedModProfile {
    /// Convert profile-resolved title setting overrides into a TOML map for
    /// `TitleSettingsState::new` (never merging `[game.<sha>.settings]` from
    /// outer `fn64.toml`).
    pub fn title_settings_toml_map(&self) -> BTreeMap<String, toml::Value> {
        let mut out = BTreeMap::new();
        for (key, value) in &self.title_settings_overrides {
            let tv = match value {
                SettingValue::Bool(b) => toml::Value::Boolean(*b),
                SettingValue::Enum(s) => toml::Value::String(s.clone()),
                SettingValue::Int(i) => toml::Value::Integer(*i),
                SettingValue::Float(f) => toml::Value::Float(f64::from(*f)),
            };
            out.insert(key.clone(), tv);
        }
        out
    }

    #[cfg(fn64_runtime_rom)]
    pub fn take_prepared_rom(&mut self) -> Result<fn64_session::PreparedRom, ModProfileError> {
        let prepared = self
            .prepared_rom
            .take()
            .ok_or_else(|| ModProfileError::Discovery("prepared ROM already consumed".into()))?;
        let provenance = fn64_session::ModProfileProvenance::try_new(
            *self.source_sha256.as_bytes(),
            *self.derived_sha256.as_bytes(),
            *self.receipt_sha256.as_bytes(),
            *self.sim_policy_sha256.as_bytes(),
            self.patch_steps.clone(),
        )
        .map_err(|e| ModProfileError::Discovery(e.to_string()))?;
        prepared
            .try_with_mod_profile_provenance(provenance)
            .map_err(|e| ModProfileError::Discovery(e.to_string()))
    }
}

/// Outer data root = parent of the outer saves directory.
pub fn outer_data_root(outer_paths: &ProfilePaths) -> PathBuf {
    outer_paths
        .saves_dir()
        .parent()
        .unwrap_or_else(|| outer_paths.saves_dir())
        .to_path_buf()
}

/// Isolated child profile root: `<outer-saves-parent>/mods/v1/<B>/<R>`.
pub fn child_profile_root(
    outer_paths: &ProfilePaths,
    source_sha256: SourceRomDigest,
    receipt_sha256: ProfileReceiptDigest,
) -> PathBuf {
    outer_data_root(outer_paths)
        .join("mods")
        .join("v1")
        .join(source_sha256.to_hex())
        .join(receipt_sha256.to_hex())
}

/// Owner-only local approval file path: `<outer-saves-parent>/mods/approvals/<R>`.
pub fn approval_file_path(outer_paths: &ProfilePaths, receipt_sha256: ProfileReceiptDigest) -> PathBuf {
    outer_data_root(outer_paths)
        .join("mods")
        .join("approvals")
        .join(receipt_sha256.to_hex())
}

/// Verify whether `receipt_sha256` has an intact, owner-only local approval
/// matching `expected_canonical_bytes`. Fails closed if the approval file
/// exists but is corrupted, a symlink, overly permissive, or mismatched.
pub fn check_receipt_approved(
    outer_paths: &ProfilePaths,
    receipt_sha256: ProfileReceiptDigest,
    expected_canonical_bytes: &[u8],
) -> Result<bool, ModProfileError> {
    let path = approval_file_path(outer_paths, receipt_sha256);
    match fs::symlink_metadata(&path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(ModProfileError::StorageIo { path, source }),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(ModProfileError::CorruptStoredArtifact {
                    path,
                    detail: "approval entry is not a regular non-symlink file".into(),
                });
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                if (meta.permissions().mode() & 0o077) != 0 {
                    return Err(ModProfileError::CorruptStoredArtifact {
                        path,
                        detail: "approval file permissions must be owner-only (0600)".into(),
                    });
                }
            }
        }
    }
    let stored = read_confined_file_once(&path, &path.display().to_string(), MAX_MANIFEST_BYTES * 4)
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: path.clone(),
            detail: e.to_string(),
        })?;
    let recomputed = recompute_receipt_digest(&stored).ok_or_else(|| {
        ModProfileError::CorruptStoredArtifact {
            path: path.clone(),
            detail: "stored approval bytes missing fn64.mod.receipt.v1 domain".into(),
        }
    })?;
    if recomputed != receipt_sha256 || stored.as_slice() != expected_canonical_bytes {
        return Err(ModProfileError::CorruptStoredArtifact {
            path,
            detail: "stored approval receipt bytes do not match current resolved profile".into(),
        });
    }
    Ok(true)
}

/// Atomically persist owner-only local approval at `<outer-data-root>/mods/approvals/<R>`.
pub fn record_receipt_approval(
    outer_paths: &ProfilePaths,
    receipt_sha256: ProfileReceiptDigest,
    canonical_bytes: &[u8],
) -> Result<PathBuf, ModProfileError> {
    let path = approval_file_path(outer_paths, receipt_sha256);
    if let Some(parent) = path.parent() {
        create_dir_owner_only(parent)?;
    }
    write_file_atomic(&path, canonical_bytes, true)?;
    Ok(path)
}

/// Materialize the child profile directory structure (`saves/`, `states/`,
/// `config/`, `textures/<D>/`), verify/write `receipt.bin`, and stage any
/// verified texture pack copy. Must ONLY be called after explicit approval.
pub fn materialize_approved_child_profile(
    resolved: &ResolvedModProfile,
    outer_paths: &ProfilePaths,
) -> Result<Option<StagedTexturePack>, ModProfileError> {
    let approved = check_receipt_approved(
        outer_paths,
        resolved.receipt_sha256,
        &resolved.canonical_receipt_bytes,
    )?;
    if !approved {
        return Err(ModProfileError::ApprovalRequired {
            receipt: resolved.receipt_sha256.to_hex(),
        });
    }

    let root = &resolved.child_profile_root;
    let first_launch = !root.exists();
    if first_launch {
        fs::create_dir_all(root).map_err(|source| ModProfileError::StorageIo {
            path: root.clone(),
            source,
        })?;
        for dir in [
            resolved.child_profile_paths.saves_dir().to_path_buf(),
            resolved.child_profile_paths.states_dir(),
            resolved
                .child_profile_paths
                .config_dir()
                .expect("isolated child profile has config dir")
                .to_path_buf(),
            resolved
                .child_profile_paths
                .textures_dir()
                .join(resolved.derived_sha256.to_hex()),
        ] {
            fs::create_dir_all(&dir).map_err(|source| ModProfileError::StorageIo {
                path: dir,
                source,
            })?;
        }
    }

    let receipt_bin = root.join("receipt.bin");
    if receipt_bin
        .try_exists()
        .map_err(|source| ModProfileError::StorageIo {
            path: receipt_bin.clone(),
            source,
        })?
    {
        let existing = read_confined_file_once(
            &receipt_bin,
            &receipt_bin.display().to_string(),
            MAX_MANIFEST_BYTES * 4,
        )
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: receipt_bin.clone(),
            detail: e.to_string(),
        })?;
        let recomputed = recompute_receipt_digest(&existing).ok_or_else(|| {
            ModProfileError::CorruptStoredArtifact {
                path: receipt_bin.clone(),
                detail: "receipt.bin missing canonical receipt domain".into(),
            }
        })?;
        if recomputed != resolved.receipt_sha256
            || existing.as_slice() != resolved.canonical_receipt_bytes.as_slice()
        {
            return Err(ModProfileError::CorruptStoredArtifact {
                path: receipt_bin,
                detail: "receipt.bin does not match current recomputed profile receipt".into(),
            });
        }
    } else {
        write_file_atomic(&receipt_bin, &resolved.canonical_receipt_bytes, false)?;
    }

    let staged_pack = match &resolved.texture_pack {
        Some(pack) => Some(
            pack.materialize_and_stage(&resolved.child_profile_paths, resolved.derived_sha256)?,
        ),
        None => None,
    };

    Ok(staged_pack)
}

/// Resolve a mod profile from disk using production `PreparedRom::discover`.
#[cfg(fn64_runtime_rom)]
pub fn resolve_mod_profile(
    rom_path: &Path,
    profile_path: &Path,
    outer_paths: &ProfilePaths,
    render_backend: RenderBackendKind,
    log_tag: Option<&'static str>,
) -> Result<ResolvedModProfile, ModProfileError> {
    let manifest = load_manifest_file(profile_path)?;
    let manifest_dir = profile_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let source = ingest_rom_file(rom_path)?;
    resolve_mod_profile_with(
        manifest,
        manifest_dir,
        rom_path,
        profile_path,
        source,
        outer_paths,
        render_backend,
        |derived| {
            let prepared = fn64_session::PreparedRom::discover(
                &derived.bytes,
                fn64_session::DiscoverOptions {
                    log_tag,
                    ..Default::default()
                },
            )
            .map_err(|e| ModProfileError::Discovery(e.to_string()))?;
            let save_chip = inferred_chip_from_prepared(&prepared);
            let tv_type = prepared.tv_type();
            let setting_decls = runtime_derived_setting_decls(save_chip);
            Ok(DiscoveredDerivedRom {
                save_chip,
                tv_type,
                setting_decls,
                prepared_rom: Some(prepared),
            })
        },
    )
}

#[cfg(fn64_runtime_rom)]
fn inferred_chip_from_prepared(rom: &fn64_session::PreparedRom) -> CartridgeSaveChip {
    match rom.inferred_save_type() {
        None => CartridgeSaveChip::None,
        Some(fn64_runtime::SaveType::Eeprom4k) => CartridgeSaveChip::Eeprom4k,
        Some(fn64_runtime::SaveType::Eeprom16k) => CartridgeSaveChip::Eeprom16k,
        Some(fn64_runtime::SaveType::SramBanked) => CartridgeSaveChip::SramBanked,
        Some(fn64_runtime::SaveType::FlashRam) => CartridgeSaveChip::FlashRam,
        Some(fn64_runtime::SaveType::ControllerPak) => CartridgeSaveChip::None,
    }
}

/// Declarative settings exposed for a runtime-discovered ROM image (matches
/// `LinkedTitlePlugin::settings()` for a runtime manifest without a video
/// profile, where `controller-pak` defaults to `true` iff `save_chip == None`).
pub(crate) fn runtime_derived_setting_decls(save_chip: CartridgeSaveChip) -> &'static [SettingDecl] {
    use crate::title::TitlePlugin as _;
    static MANIFEST_WITH_SAVE: fn64_boot_harness::TitleManifest = fn64_boot_harness::TitleManifest {
        title: "runtime-mod-profile",
        normalized_rom_sha256: "0000000000000000000000000000000000000000000000000000000000000000",
        boot_context_sha256: None,
        video_profile_id: None,
        save_chip: CartridgeSaveChip::SramBanked,
        cart_handle_vram: None,
        resident_sections: None,
        tv_standard: TvType::Ntsc,
        port_count: 4,
        accepted_inputs: &[],
    };
    let plugin = if save_chip == CartridgeSaveChip::None {
        crate::title::LinkedTitlePlugin::new(&MANIFEST_WITH_SAVE).with_controller_pak_by_default()
    } else {
        crate::title::LinkedTitlePlugin::new(&MANIFEST_WITH_SAVE)
    };
    plugin.settings()
}

/// Core resolution pipeline following M2.2's strict order:
/// 1. Manifest + graph checks (already completed before entering here) + mode checks
/// 2. Normalized base ROM digest verification before any payload reads
/// 3. Ordered patch stack -> final image `D`
/// 4. Pure discovery on `D` (zero title callbacks executed)
/// 5. Resolved settings (in-memory only, declared defaults + overrides)
/// 6. Merged single `MemoryRuleGroup` + global dense sequences + writer overlap check
/// 7. Strict F1 texture pack validation + `fn64.pack.tree.v1`
/// 8. Exact per-package permission set equality
/// 9. Canonical `S` (`fn64.mod.sim.v1`) and `R` (`fn64.mod.receipt.v1`) + child paths + preview
#[allow(clippy::too_many_arguments)]
pub fn resolve_mod_profile_with(
    manifest: ModProfileManifest,
    manifest_dir: &Path,
    rom_path: &Path,
    profile_path: &Path,
    source: NormalizedRomImage,
    outer_paths: &ProfilePaths,
    render_backend: RenderBackendKind,
    discover: impl FnOnce(&NormalizedRomImage) -> Result<DiscoveredDerivedRom, ModProfileError>,
) -> Result<ResolvedModProfile, ModProfileError> {
    // Mode check: if any package declares a texture pack, wgpu must be selected.
    let has_texture_pack = manifest.packages.iter().any(|p| p.texture_pack.is_some());
    if has_texture_pack && render_backend != RenderBackendKind::Wgpu {
        return Err(ModProfileError::TexturePackRequiresWgpu {
            renderer: render_backend.as_str(),
        });
    }

    // Step 2: Verify normalized base ROM digest BEFORE opening any package payload.
    let source_bytes_sha: [u8; 32] = Sha256::digest(&source.bytes).into();
    if source_bytes_sha != manifest.source_sha256 {
        return Err(ModProfileError::PatchStack(
            PatchStackError::SourceDigestMismatch {
                expected: manifest.source_sha256,
                actual: source_bytes_sha,
            },
        ));
    }
    let source_sha256 = SourceRomDigest::from_bytes(source_bytes_sha);
    let source_len = source.bytes.len();

    // Step 3: Read declared patch files in execution order (package order then patch order)
    // and execute the ordered patch stack.
    let mut patch_payloads: Vec<Vec<u8>> = Vec::new();
    let mut patch_decls_flat: Vec<(usize, &super::manifest::PatchDecl)> = Vec::new();
    let mut cumulative_patch_read: u64 = 0;
    for (pkg_idx, pkg) in manifest.packages.iter().enumerate() {
        for patch in &pkg.patches {
            let resolved_path = resolve_confined_path(manifest_dir, &patch.path, false)?;
            let bytes = read_confined_file_once(&resolved_path, patch.path.as_str(), MAX_PATCH_BYTES)?;
            cumulative_patch_read = cumulative_patch_read.saturating_add(bytes.len() as u64);
            if cumulative_patch_read > PatchStackLimits::default().max_total_patch_bytes {
                return Err(ModProfileError::PatchStack(
                    PatchStackError::CumulativePatchBytesExceeded {
                        step_index: patch_payloads.len(),
                        total_bytes: cumulative_patch_read,
                        limit_bytes: PatchStackLimits::default().max_total_patch_bytes,
                    },
                ));
            }
            patch_payloads.push(bytes);
            patch_decls_flat.push((pkg_idx, patch));
        }
    }

    let stack_steps: Vec<PatchStackStep<'_>> = patch_decls_flat
        .iter()
        .zip(patch_payloads.iter())
        .map(|((_, decl), bytes)| PatchStackStep {
            format: decl.format,
            patch_bytes: bytes.as_slice(),
            expected_patch_sha256: decl.sha256,
            expected_input_sha256: decl.input_sha256,
            expected_output_sha256: decl.output_sha256,
        })
        .collect();

    let stack_result = apply_patch_stack(
        &source,
        manifest.source_sha256,
        manifest.output_sha256,
        &stack_steps,
        PatchStackLimits::default(),
    )?;

    let derived_sha256 = DerivedRomDigest::from_bytes(stack_result.final_sha256);
    let derived_image = stack_result.image;
    let patch_steps = stack_result.steps;

    // Step 4: Pure discovery on final derived bytes ONLY (no title callbacks).
    let discovered = discover(&derived_image)?;
    for decl in discovered.setting_decls {
        decl.validate_schema();
    }

    // Step 5: Resolve settings in memory from declared defaults + profile overrides.
    let mut setting_store = SettingStore::new();
    let mut title_settings_overrides: BTreeMap<String, SettingValue> = BTreeMap::new();
    let mut pkg_required_perms: Vec<BTreeSet<Permission>> =
        vec![BTreeSet::new(); manifest.packages.len()];
    let mut pkg_receipt_settings: Vec<Vec<ReceiptSettingRecord>> =
        vec![Vec::new(); manifest.packages.len()];

    for (pkg_idx, pkg) in manifest.packages.iter().enumerate() {
        if !pkg.patches.is_empty() {
            pkg_required_perms[pkg_idx].insert(Permission::ImagePatch);
        }
        for setting in &pkg.settings {
            let key = setting.key.as_str();
            if title_settings_overrides.contains_key(key) {
                return Err(ModProfileError::Setting {
                    package: pkg.id.to_string(),
                    key: key.to_owned(),
                    detail: "duplicate setting override key in profile".into(),
                });
            }
            // Explicitly reject special boot keys that are not declared title settings.
            if matches!(key, "save-type" | "flash-handle-vram") {
                return Err(ModProfileError::Setting {
                    package: pkg.id.to_string(),
                    key: key.to_owned(),
                    detail: "undeclared special boot key is forbidden in mod profiles".into(),
                });
            }
            let decl = discovered
                .setting_decls
                .iter()
                .find(|d| d.key == key)
                .ok_or_else(|| ModProfileError::Setting {
                    package: pkg.id.to_string(),
                    key: key.to_owned(),
                    detail: "unknown title setting key for derived ROM".into(),
                })?;

            let typed_val = match (decl.kind, &setting.value) {
                (SettingKind::Bool, ProfileSettingValue::Bool(b)) => SettingValue::Bool(*b),
                (SettingKind::Enum { .. }, ProfileSettingValue::Enum(s)) => {
                    SettingValue::Enum(s.clone())
                }
                (SettingKind::IntRange { .. }, ProfileSettingValue::Int(i)) => SettingValue::Int(*i),
                (SettingKind::FloatRange { .. }, ProfileSettingValue::Float(f)) => {
                    SettingValue::Float(*f)
                }
                _ => {
                    return Err(ModProfileError::Setting {
                        package: pkg.id.to_string(),
                        key: key.to_owned(),
                        detail: format!(
                            "setting kind `{}` does not match host declaration",
                            setting.value.kind_token()
                        ),
                    });
                }
            };
            setting_store
                .set(decl, typed_val.clone())
                .map_err(|err| ModProfileError::Setting {
                    package: pkg.id.to_string(),
                    key: key.to_owned(),
                    detail: err.to_string(),
                })?;
            title_settings_overrides.insert(key.to_owned(), typed_val);
            match decl.scope {
                SettingScope::Simulation => {
                    pkg_required_perms[pkg_idx].insert(Permission::SettingsSimulation);
                }
                SettingScope::Presentation => {
                    pkg_required_perms[pkg_idx].insert(Permission::SettingsPresentation);
                }
            }
            pkg_receipt_settings[pkg_idx].push(ReceiptSettingRecord {
                key: key.to_owned(),
                value: setting.value.clone(),
                scope: decl.scope,
            });
        }
    }
    let active_title_simulation_digest =
        simulation_settings_digest(discovered.setting_decls, &setting_store);

    // Step 6: Resolve and merge memory rules into ONE `MemoryRuleGroup`.
    let mut merged_rules: Vec<MemoryRule> = Vec::new();
    let mut rule_sequence_map: Vec<RuleSequenceMapping> = Vec::new();
    let mut next_global_seq: u64 = 1;

    for (pkg_idx, pkg) in manifest.packages.iter().enumerate() {
        for (file_idx, rule_decl) in pkg.memory_rules.iter().enumerate() {
            pkg_required_perms[pkg_idx].insert(Permission::MemoryRead);
            let resolved_path = resolve_confined_path(manifest_dir, &rule_decl.path, false)?;
            let bytes = read_confined_file_once(
                &resolved_path,
                rule_decl.path.as_str(),
                MAX_RULE_FILE_BYTES as usize,
            )?;
            let actual_sha: [u8; 32] = Sha256::digest(&bytes).into();
            if actual_sha != rule_decl.sha256 {
                return Err(ModProfileError::MemoryRules {
                    package: pkg.id.to_string(),
                    path: rule_decl.path.to_string(),
                    detail: format!(
                        "SHA-256 mismatch (expected {}, got {})",
                        encode_hex_32(&rule_decl.sha256),
                        encode_hex_32(&actual_sha)
                    ),
                });
            }
            let stable_default_id = format!("{}/rules-{file_idx}", pkg.id.as_str());
            let parsed_group = parse_memory_rules_bytes(
                Path::new(rule_decl.path.as_str()),
                rule_decl.format,
                &stable_default_id,
                &bytes,
            )
            .map_err(|err: MemoryRulesFileError| ModProfileError::MemoryRules {
                package: pkg.id.to_string(),
                path: rule_decl.path.to_string(),
                detail: err.to_string(),
            })?;

            // Sort validated file rules by original sequence number.
            let mut file_rules: Vec<MemoryRule> = parsed_group.rules().to_vec();
            file_rules.sort_by_key(|r| r.sequence_number);

            if merged_rules.len().saturating_add(file_rules.len()) > MAX_RULES_PER_GROUP {
                return Err(ModProfileError::MemoryRules {
                    package: pkg.id.to_string(),
                    path: rule_decl.path.to_string(),
                    detail: format!(
                        "combined rule count exceeds maximum {MAX_RULES_PER_GROUP}"
                    ),
                });
            }

            for mut rule in file_rules {
                if !matches!(rule.action, MemoryRuleAction::Watch) {
                    // Any mutator (even when disabled) requires `memory.write`.
                    pkg_required_perms[pkg_idx].insert(Permission::MemoryWrite);
                }
                let orig_id = rule.rule_id.clone();
                let orig_seq = rule.sequence_number;
                let final_id = format!("{}/{file_idx}/{orig_id}", pkg.id.as_str());
                let final_seq = next_global_seq;
                next_global_seq += 1;

                rule.rule_id = final_id.clone();
                rule.sequence_number = final_seq;
                rule_sequence_map.push(RuleSequenceMapping {
                    package_id: pkg.id.to_string(),
                    file_index: file_idx,
                    original_rule_id: orig_id,
                    original_sequence: orig_seq,
                    final_rule_id: final_id,
                    final_sequence: final_seq,
                });
                merged_rules.push(rule);
            }
        }
    }

    // Check pairwise writer overlap across ALL mutating rules (even disabled,
    // predicated, or KSEG-aliased, including partial U8/U16 overlaps).
    validate_disjoint_writer_spans(&merged_rules)?;

    let (memory_rules, expected_m1_rules_digest, active_write_once_sequences) =
        if merged_rules.is_empty() {
            (None, None, BTreeSet::new())
        } else {
            let group = MemoryRuleGroup::new("mod-profile", manifest.id.as_str(), merged_rules)
                .map_err(|err: MemoryRuleError| ModProfileError::MemoryRules {
                    package: manifest.id.to_string(),
                    path: "merged".into(),
                    detail: err.to_string(),
                })?;
            let digest = group.active_simulation_rules_digest();
            let active_wo: BTreeSet<u64> = group
                .rules()
                .iter()
                .filter(|r| r.enabled && matches!(r.action, MemoryRuleAction::WriteOnce { .. }))
                .map(|r| r.sequence_number)
                .collect();
            (Some(group), digest, active_wo)
        };

    // Step 7: Resolve strict flat F1 texture pack (if present).
    let mut resolved_pack: Option<ResolvedTexturePack> = None;
    for (pkg_idx, pkg) in manifest.packages.iter().enumerate() {
        let Some(pack_decl) = &pkg.texture_pack else {
            continue;
        };
        pkg_required_perms[pkg_idx].insert(Permission::TexturesPresent);
        let pack = resolve_strict_f1_pack(
            manifest_dir,
            pkg.id.as_str(),
            &pack_decl.path,
            pack_decl.tree_sha256,
            derived_sha256,
        )?;
        resolved_pack = Some(pack);
    }

    // Step 8: Enforce exact permission set equality per package (no missing or surplus grants).
    for (pkg_idx, pkg) in manifest.packages.iter().enumerate() {
        if pkg.permissions != pkg_required_perms[pkg_idx] {
            let fmt_set = |set: &BTreeSet<Permission>| -> String {
                set.iter()
                    .map(|p| p.token())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(ModProfileError::PermissionMismatch {
                package: pkg.id.to_string(),
                declared: fmt_set(&pkg.permissions),
                required: fmt_set(&pkg_required_perms[pkg_idx]),
            });
        }
    }

    // Step 9: Compute canonical S (`fn64.mod.sim.v1`) and R (`fn64.mod.receipt.v1`).
    let patch_tuples: Vec<CanonicalPatchTuple> = patch_steps
        .iter()
        .map(|s| CanonicalPatchTuple {
            format: s.format,
            input_sha256: s.input_sha256,
            patch_sha256: s.patch_sha256,
            output_sha256: s.output_sha256,
        })
        .collect();

    let sim_policy_sha256 = compute_sim_policy_digest(&SimPolicyInput {
        source_sha256,
        derived_sha256,
        patch_tuples: &patch_tuples,
        active_title_simulation_digest,
        active_m1_rules_digest: expected_m1_rules_digest,
        save_chip: discovered.save_chip,
        tv_type: discovered.tv_type,
    });

    let mut receipt_packages = Vec::with_capacity(manifest.packages.len());
    let mut step_cursor = 0usize;
    let mut preview_packages = Vec::with_capacity(manifest.packages.len());
    let mut all_permissions: BTreeSet<Permission> = BTreeSet::new();

    for (pkg_idx, pkg) in manifest.packages.iter().enumerate() {
        let mut pkg_patches = Vec::with_capacity(pkg.patches.len());
        for _ in 0..pkg.patches.len() {
            let step = &patch_steps[step_cursor];
            step_cursor += 1;
            pkg_patches.push(ReceiptPatchRecord {
                tuple: CanonicalPatchTuple {
                    format: step.format,
                    input_sha256: step.input_sha256,
                    patch_sha256: step.patch_sha256,
                    output_sha256: step.output_sha256,
                },
                patch_len: step.patch_len as u64,
                output_len: step.output_len as u64,
            });
        }
        let pkg_rules: Vec<ReceiptRulesRecord> = pkg
            .memory_rules
            .iter()
            .map(|r| ReceiptRulesRecord {
                format: r.format,
                file_sha256: r.sha256,
                target_sha256: r.target_sha256,
            })
            .collect();
        let pkg_pack = pkg.texture_pack.as_ref().map(|p| ReceiptPackRecord {
            tree_sha256: PackTreeDigest::from_bytes(p.tree_sha256),
            target_sha256: p.target_sha256,
        });
        let pkg_perms: Vec<Permission> = pkg.permissions.iter().copied().collect();
        all_permissions.extend(pkg.permissions.iter().copied());

        preview_packages.push(ModProfilePackagePreview {
            id: pkg.id.to_string(),
            version: pkg.version.canonical_string(),
            permissions: pkg_perms.clone(),
            patch_count: pkg.patches.len(),
            setting_count: pkg.settings.len(),
            rule_file_count: pkg.memory_rules.len(),
            has_texture_pack: pkg.texture_pack.is_some(),
        });

        receipt_packages.push(ReceiptPackageRecord {
            id: pkg.id.to_string(),
            version: pkg.version,
            dependencies: pkg
                .dependencies
                .iter()
                .map(|d| (d.id.to_string(), d.version))
                .collect(),
            permissions: pkg_perms,
            patches: pkg_patches,
            settings: std::mem::take(&mut pkg_receipt_settings[pkg_idx]),
            memory_rules: pkg_rules,
            texture_pack: pkg_pack,
        });
    }

    let (receipt_sha256, canonical_receipt_bytes) = compute_profile_receipt(&ReceiptInput {
        schema: &manifest.schema,
        id: manifest.id.as_str(),
        source_sha256,
        source_len: source_len as u64,
        derived_sha256,
        derived_len: derived_image.bytes.len() as u64,
        sim_policy_sha256,
        packages: &receipt_packages,
    });

    let child_root = child_profile_root(outer_paths, source_sha256, receipt_sha256);
    let child_paths = ProfilePaths::resolve(Some(&child_root));

    let abs_rom = std::path::absolute(rom_path).unwrap_or_else(|_| rom_path.to_path_buf());
    let abs_profile =
        std::path::absolute(profile_path).unwrap_or_else(|_| profile_path.to_path_buf());

    let mut effect_classes = Vec::new();
    if !patch_steps.is_empty() {
        effect_classes.push("rom-patch");
    }
    if all_permissions.contains(&Permission::SettingsSimulation) {
        effect_classes.push("title-settings(simulation)");
    }
    if all_permissions.contains(&Permission::SettingsPresentation) {
        effect_classes.push("title-settings(presentation)");
    }
    if all_permissions.contains(&Permission::MemoryWrite) {
        effect_classes.push("memory-rules(write)");
    } else if all_permissions.contains(&Permission::MemoryRead) {
        effect_classes.push("memory-rules(read-only)");
    }
    if resolved_pack.is_some() {
        effect_classes.push("hd-textures(presentation)");
    }

    let already_approved =
        check_receipt_approved(outer_paths, receipt_sha256, &canonical_receipt_bytes)?;

    let preview = ModProfilePreview {
        profile_id: manifest.id.to_string(),
        rom_path: abs_rom.clone(),
        profile_path: abs_profile.clone(),
        source_sha256,
        derived_sha256,
        receipt_sha256,
        sim_policy_sha256,
        derived_header_title: derived_image.header_title.clone(),
        packages: preview_packages,
        effect_classes,
        permissions: all_permissions.into_iter().collect(),
        conflicts: Vec::new(),
        isolated_profile_root: child_root.clone(),
        isolated_save_path: save_path_for_sha(child_paths.saves_dir(), &derived_sha256.to_hex()),
        isolated_states_dir: child_paths.states_dir().join(derived_sha256.to_hex()),
        already_approved,
    };

    Ok(ResolvedModProfile {
        manifest,
        rom_path: abs_rom,
        profile_path: abs_profile,
        source_sha256,
        source_len,
        derived_image,
        derived_sha256,
        patch_steps,
        save_chip: discovered.save_chip,
        tv_type: discovered.tv_type,
        setting_decls: discovered.setting_decls,
        title_settings_overrides,
        active_title_simulation_digest,
        memory_rules,
        active_write_once_sequences,
        expected_m1_rules_digest,
        rule_sequence_map,
        texture_pack: resolved_pack,
        sim_policy_sha256,
        receipt_sha256,
        canonical_receipt_bytes,
        child_profile_root: child_root,
        child_profile_paths: child_paths,
        preview,
        #[cfg(fn64_runtime_rom)]
        prepared_rom: discovered.prepared_rom,
    })
}

/// Reject any intersecting potential writer physical spans (even when disabled,
/// predicated, KSEG-aliased, or partial U8/U16 overlaps). Reads may overlap.
fn validate_disjoint_writer_spans(rules: &[MemoryRule]) -> Result<(), ModProfileError> {
    let mut writers: Vec<(u32, u32, &str)> = rules
        .iter()
        .filter(|r| !matches!(r.action, MemoryRuleAction::Watch))
        .map(|r| {
            (
                r.address.physical(),
                r.address.end_physical(r.width),
                r.rule_id.as_str(),
            )
        })
        .collect();
    writers.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for pair in writers.windows(2) {
        let (_s1, e1, id1) = pair[0];
        let (s2, e2, id2) = pair[1];
        if s2 < e1 {
            return Err(ModProfileError::MemoryRuleWriterOverlap {
                first_rule: id1.to_owned(),
                second_rule: id2.to_owned(),
                overlap_start: s2,
                overlap_end: e1.min(e2),
            });
        }
    }
    Ok(())
}

fn resolve_strict_f1_pack(
    manifest_dir: &Path,
    package_id: &str,
    rel: &RelPath,
    expected_tree_sha256: [u8; 32],
    target_sha256: DerivedRomDigest,
) -> Result<ResolvedTexturePack, ModProfileError> {
    let err = |detail: String| ModProfileError::TexturePack {
        package: package_id.to_owned(),
        path: rel.to_string(),
        detail,
    };

    let pack_dir = resolve_confined_path(manifest_dir, rel, true)?;
    let read_dir = fs::read_dir(&pack_dir).map_err(|e| err(format!("cannot read directory: {e}")))?;

    let mut raw_entries: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_lower: BTreeSet<String> = BTreeSet::new();
    for item in read_dir {
        let item = item.map_err(|e| err(format!("cannot read directory entry: {e}")))?;
        let name_os = item.file_name();
        let Some(name_str) = name_os.to_str() else {
            return Err(err("non-UTF-8 filename in flat F1 texture pack".into()));
        };
        if !seen_lower.insert(name_str.to_ascii_lowercase()) {
            return Err(err(format!("case-fold filename alias `{name_str}`")));
        }
        raw_entries.push((name_str.to_owned(), item.path()));
    }
    if raw_entries.len() > MAX_PACK_FILES {
        return Err(err(format!(
            "pack contains {} files, exceeding limit {MAX_PACK_FILES}",
            raw_entries.len()
        )));
    }
    raw_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut seen_hashes: BTreeMap<TextureHash, String> = BTreeMap::new();
    let mut entries = Vec::with_capacity(raw_entries.len());
    let mut tree_entries = Vec::with_capacity(raw_entries.len());
    let mut cumulative_encoded: u64 = 0;
    let mut cumulative_decoded: u64 = 0;

    for (file_name, path) in raw_entries {
        let sym = fs::symlink_metadata(&path)
            .map_err(|e| err(format!("cannot stat `{file_name}`: {e}")))?;
        if sym.file_type().is_symlink() {
            return Err(err(format!("symlink `{file_name}` is forbidden in F1 pack")));
        }
        if !sym.file_type().is_file() {
            return Err(err(format!(
                "non-regular entry `{file_name}` is forbidden in flat F1 pack"
            )));
        }

        // Strict canonical native PNG/KTX2 filename: `<32-lowercase-hex>.(png|ktx2)`.
        let (stem, format) = if let Some(s) = file_name.strip_suffix(".png") {
            (s, TextureOverrideFormat::Png)
        } else if let Some(s) = file_name.strip_suffix(".ktx2") {
            (s, TextureOverrideFormat::Ktx2)
        } else {
            return Err(err(format!(
                "non-canonical filename `{file_name}` (expected lowercase <32-hex>.png or .ktx2)"
            )));
        };
        let hash = TextureHash::from_str(stem).map_err(|_| {
            err(format!(
                "invalid texture hash filename `{file_name}` (expected 32 lowercase hex digits)"
            ))
        })?;
        if let Some(prev) = seen_hashes.insert(hash, file_name.clone()) {
            return Err(err(format!(
                "competing format files `{prev}` and `{file_name}` for hash {hash}"
            )));
        }

        let file_len = sym.len();
        if file_len == 0 || file_len > MAX_OVERRIDE_FILE_BYTES {
            return Err(err(format!(
                "file `{file_name}` size {file_len} outside 1..={MAX_OVERRIDE_FILE_BYTES}"
            )));
        }
        cumulative_encoded = cumulative_encoded.saturating_add(file_len);
        if cumulative_encoded > MAX_PACK_ENCODED_BYTES {
            return Err(err(format!(
                "cumulative encoded pack size exceeds {MAX_PACK_ENCODED_BYTES} bytes"
            )));
        }

        let bytes = read_confined_file_once(
            &path,
            &format!("{}/{file_name}", rel.as_str()),
            MAX_OVERRIDE_FILE_BYTES as usize,
        )?;
        if bytes.len() as u64 != file_len {
            return Err(err(format!("file `{file_name}` changed size during read")));
        }
        let file_sha256: [u8; 32] = Sha256::digest(&bytes).into();

        let (width, height, mip_levels, decoded_bytes) = match format {
            TextureOverrideFormat::Png => {
                let decoded = decode_png(&bytes).map_err(|e: TexturePackError| {
                    err(format!("invalid PNG `{file_name}`: {e}"))
                })?;
                let w = decoded.width();
                let h = decoded.height();
                let (mips, total_bytes) = full_mip_chain_rgba8_bytes(w, h);
                (w, h, mips, total_bytes)
            }
            TextureOverrideFormat::Ktx2 => {
                let img = decode_ktx2(&bytes).map_err(|e: TexturePackError| {
                    err(format!("invalid KTX2 `{file_name}`: {e}"))
                })?;
                let total_bytes: u64 = img.mip_levels().iter().map(|m| m.len() as u64).sum();
                (img.width(), img.height(), img.mip_level_count(), total_bytes)
            }
        };

        cumulative_decoded = cumulative_decoded.saturating_add(decoded_bytes);
        if cumulative_decoded > MAX_PACK_DECODED_BYTES {
            return Err(err(format!(
                "cumulative decoded pack pixel bytes exceed {MAX_PACK_DECODED_BYTES} bytes"
            )));
        }

        tree_entries.push(PackTreeEntry {
            canonical_filename: file_name.clone(),
            length: bytes.len() as u64,
            file_sha256,
        });
        entries.push(ResolvedTextureEntry {
            hash,
            canonical_filename: file_name,
            format,
            width,
            height,
            mip_levels,
            file_sha256,
            encoded_bytes: Arc::from(bytes),
        });
    }

    let actual_tree = compute_pack_tree_digest(&tree_entries);
    if *actual_tree.as_bytes() != expected_tree_sha256 {
        return Err(err(format!(
            "pack tree SHA-256 mismatch (expected {}, got {})",
            encode_hex_32(&expected_tree_sha256),
            actual_tree.to_hex()
        )));
    }

    Ok(ResolvedTexturePack {
        tree_sha256: actual_tree,
        target_sha256,
        entries,
    })
}

fn full_mip_chain_rgba8_bytes(width: u32, height: u32) -> (u32, u64) {
    let mut w = u64::from(width);
    let mut h = u64::from(height);
    let mut levels = 0u32;
    let mut total = 0u64;
    loop {
        levels += 1;
        total = total.saturating_add(w.saturating_mul(h).saturating_mul(4));
        if w <= 1 && h <= 1 {
            break;
        }
        w = (w / 2).max(1);
        h = (h / 2).max(1);
    }
    (levels, total)
}

fn create_dir_owner_only(dir: &Path) -> Result<(), ModProfileError> {
    fs::create_dir_all(dir).map_err(|source| ModProfileError::StorageIo {
        path: dir.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_file_atomic(
    dst: &Path,
    bytes: &[u8],
    owner_only: bool,
) -> Result<(), ModProfileError> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| ModProfileError::StorageIo {
        path: parent.to_path_buf(),
        source,
    })?;
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let (tmp_path, mut file) = loop {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(".modprof.{}.{seq}.tmp", std::process::id());
        let tmp = parent.join(name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if owner_only {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(ModProfileError::StorageIo { path: tmp, source }),
        }
    };
    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(ModProfileError::StorageIo {
            path: tmp_path,
            source,
        });
    }
    if let Err(source) = fs::rename(&tmp_path, dst) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ModProfileError::StorageIo {
            path: dst.to_path_buf(),
            source,
        });
    }
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[allow(dead_code)]
pub fn parse_and_validate_manifest_str(toml_str: &str) -> Result<ModProfileManifest, ManifestError> {
    parse_manifest_bytes(toml_str.as_bytes())
}

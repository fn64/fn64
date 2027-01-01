//! End-to-end M2 mod profile resolution, validation, approval storage, and
//! post-confirmation child profile materialization.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use fn64_abi::extension::HostConfirmedDataRange;
use fn64_abi::memory_rules::{
    MemoryRule, MemoryRuleAction, MemoryRuleError, MemoryRuleGroup, MAX_RULES_PER_GROUP,
};
use fn64_boot_harness::{CartridgeSaveChip, TvType};
use fn64_render_wgpu::texture_pack::{
    decode_ktx2, decode_png, StagedTexturePack, TextureHash, TextureOverrideFormat,
    TextureOverrideSource, TexturePackError, VerifiedTexturePackEntry, MAX_OVERRIDE_FILE_BYTES,
    MAX_OVERRIDE_TEXTURE_DIM,
};
#[cfg(fn64_runtime_rom)]
use fn64_rom_intake::ingest_rom_file;
use fn64_rom_intake::{
    NormalizedRomImage, PatchStackError, PatchStackLimits, PatchStackRunner, PatchStackStep,
    PatchStackStepReceipt, RomIntakeError, MAX_PATCH_BYTES,
};
use fn64_ui::{
    simulation_settings_digest, SettingDecl, SettingKind, SettingScope, SettingStore, SettingValue,
};
use sha2::{Digest, Sha256};

use super::extension::{
    find_manifest_extension, resolve_extension, ExtensionDigest, ResolvedExtension,
};
#[cfg(fn64_runtime_rom)]
use super::manifest::load_manifest_with_dir;
use super::manifest::{
    open_confined_rel_dir_from, parse_manifest_bytes, read_confined_rel_file_once_from,
    read_file_bounded, ManifestError, ModProfileManifest, Permission, PinnedDirHandle,
    ProfileSettingValue, RelPath, MAX_MANIFEST_BYTES,
};
use super::preview::{ModProfilePackagePreview, ModProfilePatchPreview, ModProfilePreview};
use super::receipt::{
    compute_pack_tree_digest, compute_profile_receipt_with_extension,
    compute_sim_policy_digest_with_extension, encode_hex_32, recompute_receipt_digest,
    CanonicalPatchTuple, DerivedRomDigest, PackTreeDigest, PackTreeEntry, ProfileReceiptDigest,
    ProfileSimPolicyDigest, ReceiptInput, ReceiptPackRecord, ReceiptPackageRecord,
    ReceiptPatchRecord, ReceiptRulesRecord, ReceiptSettingRecord, SimPolicyInput, SourceRomDigest,
};
use crate::cli::RenderBackendKind;
use crate::memory_rules::{parse_memory_rules_bytes, MemoryRulesFileError, MAX_RULE_FILE_BYTES};
use crate::profile_paths::ProfilePaths;
use crate::save_file::save_path_for_sha;

pub const MAX_PACK_FILES: usize = 4_096;
pub const MAX_PACK_ENCODED_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_PACK_DECODED_BYTES: u64 = 512 * 1024 * 1024;

/// Disjoint sequence-number base for read-only `Watch` rules so adding,
/// removing, or reordering watch-only rules never shifts the dense sequence
/// numbers (`1..`) of simulation-mutating rules hashed into M1's digest and `S`.
const WATCH_RULE_SEQUENCE_BASE: u64 = 1u64 << 32;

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
    #[error("mod profile declares a WASM extension, but this build was compiled without `--features wasm-extensions`")]
    WasmExtensionsFeatureDisabled,
    #[error("package `{package}` WASM extension `{path}`: {detail}")]
    Extension {
        package: String,
        path: String,
        detail: String,
    },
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

        let cache_handle =
            PinnedDirHandle::open_root(&cache_dir, &cache_dir.display().to_string()).map_err(
                |e| ModProfileError::CorruptStoredArtifact {
                    path: cache_dir.clone(),
                    detail: e.to_string(),
                },
            )?;
        let cache_names = cache_handle
            .list_entries_bounded(&cache_dir.display().to_string(), MAX_PACK_FILES + 16)
            .map_err(|e| ModProfileError::CorruptStoredArtifact {
                path: cache_dir.clone(),
                detail: e.to_string(),
            })?;
        for name_str in &cache_names {
            if name_str.starts_with('.') {
                continue;
            }
            if !expected_names.contains(name_str.as_str()) {
                return Err(ModProfileError::CorruptStoredArtifact {
                    path: cache_dir.join(name_str),
                    detail: "unexpected file in content-addressed pack cache".into(),
                });
            }
        }

        let mut staged_entries = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let dst = cache_dir.join(&entry.canonical_filename);
            if let Some(file) = cache_handle
                .open_regular_file_component(&entry.canonical_filename, &dst.display().to_string())
                .map_err(|e| ModProfileError::CorruptStoredArtifact {
                    path: dst.clone(),
                    detail: e.to_string(),
                })?
            {
                let existing = read_file_bounded(
                    file,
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
    pub extension: Option<ResolvedExtension>,
    pub extension_digest: Option<ExtensionDigest>,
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

    /// Why this resolved mod profile is ineligible for native AOT compilation,
    /// caching, or execution under `aot-cache/<D>/`, if so.
    ///
    /// Native AOT requires:
    /// - A distinct post-patch derived ROM (`D != B`) so settings-only profiles
    ///   never share `aot-cache/<B>/` or crash/trial markers with the base ROM.
    /// - No declared memory rules and no WASM extension, keeping mutating
    ///   rule/extension sessions on the dynamic-mapped runtime.
    pub fn native_aot_ineligible_reason(&self) -> Option<&'static str> {
        if self.source_sha256.as_bytes() == self.derived_sha256.as_bytes() {
            return Some(
                "settings-only mod profile shares base ROM digest; keeping base aot-cache isolated on dynamic runtime",
            );
        }
        if self.expected_m1_rules_digest.is_some() || self.memory_rules.is_some() {
            return Some(
                "mod profile declares memory rules; running on isolated dynamic runtime",
            );
        }
        if self.extension_digest.is_some() || self.extension.is_some() {
            return Some(
                "mod profile declares a WASM extension; running on isolated dynamic runtime",
            );
        }
        None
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

/// Verify owner-only ownership (`uid == geteuid()`) and permissions
/// (`mode & 0o077 == 0`) directly on an opened handle's `fstat` metadata.
/// Fails closed on non-Unix platforms where owner-only DACL verification is
/// unavailable without external platform crates.
fn verify_owner_only_metadata(meta: &fs::Metadata, path: &Path, kind: &str) -> Result<(), ModProfileError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(ModProfileError::CorruptStoredArtifact {
                path: path.to_path_buf(),
                detail: format!("{kind} is not owned by the current user"),
            });
        }
        if (meta.mode() & 0o077) != 0 {
            return Err(ModProfileError::CorruptStoredArtifact {
                path: path.to_path_buf(),
                detail: format!("{kind} permissions must be owner-only (no group/other access)"),
            });
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Err(ModProfileError::CorruptStoredArtifact {
            path: path.to_path_buf(),
            detail: format!("cannot verify owner-only {kind} ownership/permissions on this platform"),
        })
    }
}

/// Verify whether `receipt_sha256` has an intact, owner-only local approval
/// matching `expected_canonical_bytes`. Walks `mods/approvals/<R>` strictly
/// through pinned directory handles (`openat(..., O_NOFOLLOW)`) and validates
/// ownership + permissions on the opened `fstat` handles themselves.
pub fn check_receipt_approved(
    outer_paths: &ProfilePaths,
    receipt_sha256: ProfileReceiptDigest,
    expected_canonical_bytes: &[u8],
) -> Result<bool, ModProfileError> {
    let data_root = outer_data_root(outer_paths);
    let path = approval_file_path(outer_paths, receipt_sha256);
    if !data_root.exists() {
        return Ok(false);
    }
    let root_handle =
        PinnedDirHandle::open_root(&data_root, &data_root.display().to_string()).map_err(|e| {
            ModProfileError::CorruptStoredArtifact {
                path: data_root.clone(),
                detail: e.to_string(),
            }
        })?;
    let Some(mods_handle) = root_handle
        .open_subdir_component("mods", &data_root.join("mods").display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: data_root.join("mods"),
            detail: e.to_string(),
        })?
    else {
        return Ok(false);
    };
    let approvals_dir = data_root.join("mods").join("approvals");
    let Some(approvals_handle) = mods_handle
        .open_subdir_component("approvals", &approvals_dir.display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: approvals_dir.clone(),
            detail: e.to_string(),
        })?
    else {
        return Ok(false);
    };

    let receipt_hex = receipt_sha256.to_hex();
    let Some(file) = approvals_handle
        .open_regular_file_component(&receipt_hex, &path.display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: path.clone(),
            detail: e.to_string(),
        })?
    else {
        return Ok(false);
    };

    // Verify ownership & permissions on BOTH the opened approvals directory fd
    // and the opened approval file handle (`fstat`).
    let dir_meta = approvals_handle
        .metadata(&approvals_dir.display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: approvals_dir.clone(),
            detail: e.to_string(),
        })?;
    verify_owner_only_metadata(&dir_meta, &approvals_dir, "approval directory")?;

    let file_meta = file.metadata().map_err(|source| ModProfileError::StorageIo {
        path: path.clone(),
        source,
    })?;
    if !file_meta.file_type().is_file() {
        return Err(ModProfileError::CorruptStoredArtifact {
            path,
            detail: "approval entry is not a regular file".into(),
        });
    }
    verify_owner_only_metadata(&file_meta, &path, "approval file")?;

    let stored = read_file_bounded(file, &path.display().to_string(), MAX_MANIFEST_BYTES * 4)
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
    let data_root = outer_data_root(outer_paths);
    let mods_dir = data_root.join("mods");
    let approvals_dir = mods_dir.join("approvals");
    if mods_dir.exists() {
        let root_h = PinnedDirHandle::open_root(&data_root, &data_root.display().to_string())
            .map_err(|e| ModProfileError::CorruptStoredArtifact {
                path: data_root.clone(),
                detail: e.to_string(),
            })?;
        let _ = root_h
            .open_subdir_component("mods", &mods_dir.display().to_string())
            .map_err(|e| ModProfileError::CorruptStoredArtifact {
                path: mods_dir.clone(),
                detail: e.to_string(),
            })?;
    }
    create_dir_owner_only(&approvals_dir)?;
    write_file_atomic(&path, canonical_bytes, true)?;
    Ok(path)
}

/// Materialize the child profile directory structure (`saves/`, `states/`,
/// `config/`, `textures/<D>/`), verify/write `receipt.bin`, and stage any
/// verified texture pack copy. Must ONLY be called after explicit approval.
///
/// Confinement & missing-folder invariants:
/// - Rejects symlinks or non-directory escapes at `mods/`, `mods/v1/`,
///   `mods/v1/<B>/`, `mods/v1/<B>/<R>/`, and every child folder (`saves/`,
///   `states/`, `config/`, `textures/`, `textures/<D>/`).
/// - First launch creates all child directories explicitly.
/// - Subsequent launches require every child directory and `receipt.bin` to
///   already exist intact (never recreating missing folders) and reject any
///   symlinked `<D>.sav` or `<D>.p1.mpk` inside `saves/`.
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

    let data_root = outer_data_root(outer_paths);
    let root = &resolved.child_profile_root;
    let source_hex = resolved.source_sha256.to_hex();
    let receipt_hex = resolved.receipt_sha256.to_hex();
    let derived_hex = resolved.derived_sha256.to_hex();

    // Ensure every existing ancestor between `data_root` and `root` is a real
    // non-symlink directory BEFORE creating or opening anything inside `root`.
    let mut walk_path = data_root.clone();
    if walk_path.exists() {
        let mut handle =
            PinnedDirHandle::open_root(&walk_path, &walk_path.display().to_string()).map_err(
                |e| ModProfileError::CorruptStoredArtifact {
                    path: walk_path.clone(),
                    detail: e.to_string(),
                },
            )?;
        for seg in ["mods", "v1", source_hex.as_str(), receipt_hex.as_str()] {
            walk_path.push(seg);
            match handle.open_subdir_component(seg, &walk_path.display().to_string()) {
                Ok(Some(next)) => handle = next,
                Ok(None) => break,
                Err(e) => {
                    return Err(ModProfileError::CorruptStoredArtifact {
                        path: walk_path,
                        detail: e.to_string(),
                    });
                }
            }
        }
    }

    let first_launch = match fs::symlink_metadata(root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => true,
        Err(source) => {
            return Err(ModProfileError::StorageIo {
                path: root.clone(),
                source,
            })
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(ModProfileError::CorruptStoredArtifact {
                    path: root.clone(),
                    detail: "child profile root is a symlink or non-directory".into(),
                });
            }
            false
        }
    };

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
                .states_dir()
                .join(&derived_hex),
            resolved
                .child_profile_paths
                .states_dir()
                .join(&derived_hex)
                .join("undo"),
            resolved
                .child_profile_paths
                .config_dir()
                .expect("isolated child profile has config dir")
                .to_path_buf(),
            resolved
                .child_profile_paths
                .textures_dir()
                .join(&derived_hex),
        ] {
            fs::create_dir_all(&dir).map_err(|source| ModProfileError::StorageIo {
                path: dir,
                source,
            })?;
        }
    }

    // Re-walk the full child profile hierarchy through pinned directory handles
    // to enforce confinement and verify all required subfolders exist on reuse.
    let data_handle =
        PinnedDirHandle::open_root(&data_root, &data_root.display().to_string()).map_err(|e| {
            ModProfileError::CorruptStoredArtifact {
                path: data_root.clone(),
                detail: e.to_string(),
            }
        })?;
    let mut child_handle = data_handle;
    let mut cur_path = data_root;
    for seg in ["mods", "v1", source_hex.as_str(), receipt_hex.as_str()] {
        cur_path.push(seg);
        child_handle = child_handle
            .open_subdir_component(seg, &cur_path.display().to_string())
            .map_err(|e| ModProfileError::CorruptStoredArtifact {
                path: cur_path.clone(),
                detail: e.to_string(),
            })?
            .ok_or_else(|| ModProfileError::CorruptStoredArtifact {
                path: cur_path.clone(),
                detail: format!("child profile directory `{seg}` missing"),
            })?;
    }

    let saves_handle = child_handle
        .open_subdir_component("saves", &root.join("saves").display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: root.join("saves"),
            detail: e.to_string(),
        })?
        .ok_or_else(|| ModProfileError::CorruptStoredArtifact {
            path: root.join("saves"),
            detail: "existing child profile is missing required `saves/` directory".into(),
        })?;
    let states_path = root.join("states");
    let states_handle = child_handle
        .open_subdir_component("states", &states_path.display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: states_path.clone(),
            detail: e.to_string(),
        })?
        .ok_or_else(|| ModProfileError::CorruptStoredArtifact {
            path: states_path.clone(),
            detail: "existing child profile is missing required `states/` directory".into(),
        })?;
    // Verify `states/<D>.lock` and legacy `states/profile.lock` (if present),
    // `states/<D>/`, and `states/<D>/undo/` through pinned handles so symlinks
    // cannot escape.
    let per_game_lock_name = format!("{derived_hex}.lock");
    for lock_name in [per_game_lock_name.as_str(), "profile.lock"] {
        let states_lock_path = states_path.join(lock_name);
        let _ = states_handle
            .open_regular_file_component(lock_name, &states_lock_path.display().to_string())
            .map_err(|e| ModProfileError::CorruptStoredArtifact {
                path: states_lock_path,
                detail: e.to_string(),
            })?;
    }
    let derived_states_path = states_path.join(&derived_hex);
    if let Some(derived_states_handle) = states_handle
        .open_subdir_component(&derived_hex, &derived_states_path.display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: derived_states_path.clone(),
            detail: e.to_string(),
        })?
    {
        let undo_path = derived_states_path.join("undo");
        let _ = derived_states_handle
            .open_subdir_component("undo", &undo_path.display().to_string())
            .map_err(|e| ModProfileError::CorruptStoredArtifact {
                path: undo_path,
                detail: e.to_string(),
            })?;
    }
    let config_path = root.join("config");
    child_handle
        .open_subdir_component("config", &config_path.display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: config_path.clone(),
            detail: e.to_string(),
        })?
        .ok_or_else(|| ModProfileError::CorruptStoredArtifact {
            path: config_path,
            detail: "existing child profile is missing required `config/` directory".into(),
        })?;
    let textures_handle = child_handle
        .open_subdir_component("textures", &root.join("textures").display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: root.join("textures"),
            detail: e.to_string(),
        })?
        .ok_or_else(|| ModProfileError::CorruptStoredArtifact {
            path: root.join("textures"),
            detail: "existing child profile is missing required `textures/` directory".into(),
        })?;
    let derived_tex_path = root.join("textures").join(&derived_hex);
    textures_handle
        .open_subdir_component(&derived_hex, &derived_tex_path.display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: derived_tex_path.clone(),
            detail: e.to_string(),
        })?
        .ok_or_else(|| ModProfileError::CorruptStoredArtifact {
            path: derived_tex_path,
            detail: format!(
                "existing child profile is missing required `textures/{derived_hex}/` directory"
            ),
        })?;

    // Reject symlinked or non-regular child cartridge save / Controller Pak files.
    for save_name in [
        format!("{derived_hex}.sav"),
        format!("{derived_hex}.sav.lock"),
        format!("{derived_hex}.p1.mpk"),
        format!("{derived_hex}.p1.mpk.lock"),
    ] {
        let save_path = root.join("saves").join(&save_name);
        let _ = saves_handle
            .open_regular_file_component(&save_name, &save_path.display().to_string())
            .map_err(|e| ModProfileError::CorruptStoredArtifact {
                path: save_path,
                detail: e.to_string(),
            })?;
    }

    let receipt_bin = root.join("receipt.bin");
    match child_handle
        .open_regular_file_component("receipt.bin", &receipt_bin.display().to_string())
        .map_err(|e| ModProfileError::CorruptStoredArtifact {
            path: receipt_bin.clone(),
            detail: e.to_string(),
        })? {
        Some(file) => {
            let existing = read_file_bounded(
                file,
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
        }
        None if first_launch => {
            write_file_atomic(&receipt_bin, &resolved.canonical_receipt_bytes, false)?;
        }
        None => {
            return Err(ModProfileError::CorruptStoredArtifact {
                path: receipt_bin,
                detail: "existing child profile is missing receipt.bin".into(),
            });
        }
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
///
/// Opens ONE pinned directory handle for the manifest directory up front,
/// reads the manifest through that same handle, and passes that same pinned
/// handle to every patch, memory-rule, and texture-pack read.
#[cfg(fn64_runtime_rom)]
pub fn resolve_mod_profile(
    rom_path: &Path,
    profile_path: &Path,
    outer_paths: &ProfilePaths,
    render_backend: RenderBackendKind,
    log_tag: Option<&'static str>,
) -> Result<ResolvedModProfile, ModProfileError> {
    let (manifest, manifest_dir_handle) = load_manifest_with_dir(profile_path)?;
    let source = ingest_rom_file(rom_path)?;
    resolve_mod_profile_with_handle(
        manifest,
        &manifest_dir_handle,
        rom_path,
        profile_path,
        source,
        outer_paths,
        render_backend,
        &[],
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

/// Shared Controller Pak default rule for profiled derived cartridges: both
/// `resolve_mod_profile` (which computes `S`) and `Shell::boot_inner` (which
/// constructs `TitleSettingsState` and boots the session) MUST call this helper
/// so `S` and the live booted accessory configuration always agree identically.
pub const fn mod_profile_controller_pak_default(save_chip: CartridgeSaveChip) -> bool {
    matches!(save_chip, CartridgeSaveChip::None)
}

/// Declarative settings exposed for a runtime-discovered ROM image (matches
/// `LinkedTitlePlugin::settings()` for a runtime manifest without a video
/// profile, where `controller-pak` defaults to
/// [`mod_profile_controller_pak_default`]).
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
    let plugin = if mod_profile_controller_pak_default(save_chip) {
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
    resolve_mod_profile_with_ranges(
        manifest,
        manifest_dir,
        rom_path,
        profile_path,
        source,
        outer_paths,
        render_backend,
        &[],
        discover,
    )
}

/// Same as [`resolve_mod_profile_with`], supplying explicit host-confirmed
/// non-executable RDRAM data ranges for `fn64.mod-profile.v2` extension cells.
#[allow(clippy::too_many_arguments)]
pub fn resolve_mod_profile_with_ranges(
    manifest: ModProfileManifest,
    manifest_dir: &Path,
    rom_path: &Path,
    profile_path: &Path,
    source: NormalizedRomImage,
    outer_paths: &ProfilePaths,
    render_backend: RenderBackendKind,
    confirmed_data_ranges: &[HostConfirmedDataRange],
    discover: impl FnOnce(&NormalizedRomImage) -> Result<DiscoveredDerivedRom, ModProfileError>,
) -> Result<ResolvedModProfile, ModProfileError> {
    let manifest_dir_handle =
        PinnedDirHandle::open_root(manifest_dir, &manifest_dir.display().to_string())?;
    resolve_mod_profile_with_handle(
        manifest,
        &manifest_dir_handle,
        rom_path,
        profile_path,
        source,
        outer_paths,
        render_backend,
        confirmed_data_ranges,
        discover,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_mod_profile_with_handle(
    manifest: ModProfileManifest,
    manifest_dir_handle: &PinnedDirHandle,
    rom_path: &Path,
    profile_path: &Path,
    source: NormalizedRomImage,
    outer_paths: &ProfilePaths,
    render_backend: RenderBackendKind,
    confirmed_data_ranges: &[HostConfirmedDataRange],
    discover: impl FnOnce(&NormalizedRomImage) -> Result<DiscoveredDerivedRom, ModProfileError>,
) -> Result<ResolvedModProfile, ModProfileError> {
    // Mode check: if any package declares an extension and the feature is off,
    // reject immediately at preview before opening any payload.
    if find_manifest_extension(&manifest).is_some() && !cfg!(feature = "wasm-extensions") {
        return Err(ModProfileError::WasmExtensionsFeatureDisabled);
    }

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

    // Step 3: Stream, validate, and apply declared patch files one step at a
    // time in execution order (package order then patch order), enforcing
    // remaining patch and decoded-output budgets BEFORE opening/decoding each
    // step and dropping each patch buffer immediately after its step finishes.
    let limits = PatchStackLimits::default();
    let mut runner = PatchStackRunner::new(&source, manifest.source_sha256, limits)?;
    for pkg in &manifest.packages {
        for patch in &pkg.patches {
            let remaining_patch = runner.remaining_patch_bytes();
            let step_index = runner.completed_steps();
            if remaining_patch == 0 {
                return Err(ModProfileError::PatchStack(
                    PatchStackError::CumulativePatchBytesExceeded {
                        step_index,
                        total_bytes: limits.max_total_patch_bytes.saturating_add(1),
                        limit_bytes: limits.max_total_patch_bytes,
                    },
                ));
            }
            let max_step_read = remaining_patch.min(MAX_PATCH_BYTES as u64) as usize;
            let bytes =
                match read_confined_rel_file_once_from(manifest_dir_handle, &patch.path, max_step_read) {
                Ok(b) => b,
                Err(ManifestError::LimitExceeded { .. })
                    if max_step_read < MAX_PATCH_BYTES =>
                {
                    return Err(ModProfileError::PatchStack(
                        PatchStackError::CumulativePatchBytesExceeded {
                            step_index,
                            total_bytes: limits.max_total_patch_bytes.saturating_add(1),
                            limit_bytes: limits.max_total_patch_bytes,
                        },
                    ));
                }
                Err(err) => return Err(ModProfileError::Manifest(err)),
            };
            runner.apply_step(PatchStackStep {
                format: patch.format,
                patch_bytes: bytes.as_slice(),
                expected_patch_sha256: patch.sha256,
                expected_input_sha256: patch.input_sha256,
                expected_output_sha256: patch.output_sha256,
            })?;
        }
    }

    let stack_result = runner.finish(manifest.output_sha256)?;

    let derived_sha256 = DerivedRomDigest::from_bytes(stack_result.final_sha256);
    let derived_image = stack_result.image;
    let patch_steps = stack_result.steps;

    // Step 4: Pure discovery on final derived bytes ONLY (no title callbacks).
    let discovered = discover(&derived_image)?;
    for decl in discovered.setting_decls {
        decl.validate_schema();
    }

    let ProfileAssets {
        title_settings_overrides,
        active_title_simulation_digest,
        memory_rules,
        active_write_once_sequences,
        expected_m1_rules_digest,
        rule_sequence_map,
        mut pkg_receipt_settings,
        resolved_pack,
        resolved_extension,
    } = resolve_assets(
        &manifest,
        manifest_dir_handle,
        discovered.setting_decls,
        derived_sha256,
        confirmed_data_ranges,
    )?;
    let extension_digest = resolved_extension.as_ref().map(|e| e.extension_digest);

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

    let sim_policy_sha256 = compute_sim_policy_digest_with_extension(
        &SimPolicyInput {
            source_sha256,
            derived_sha256,
            patch_tuples: &patch_tuples,
            active_title_simulation_digest,
            active_m1_rules_digest: expected_m1_rules_digest,
            save_chip: discovered.save_chip,
            tv_type: discovered.tv_type,
        },
        extension_digest,
    );

    let mut receipt_packages = Vec::with_capacity(manifest.packages.len());
    let mut step_cursor = 0usize;
    let mut preview_packages = Vec::with_capacity(manifest.packages.len());
    let mut all_permissions: BTreeSet<Permission> = BTreeSet::new();

    for (pkg_idx, pkg) in manifest.packages.iter().enumerate() {
        let mut pkg_patches = Vec::with_capacity(pkg.patches.len());
        let mut pkg_patch_previews = Vec::with_capacity(pkg.patches.len());
        for decl in &pkg.patches {
            let step = &patch_steps[step_cursor];
            step_cursor += 1;
            pkg_patch_previews.push(ModProfilePatchPreview {
                step_index: step.step_index,
                format: step.format,
                path: decl.path.as_str().to_owned(),
                input_sha256: step.input_sha256,
                patch_sha256: step.patch_sha256,
                output_sha256: step.output_sha256,
                patch_len: step.patch_len,
                output_len: step.output_len,
                source_verified_by_patch: step.source_verified_by_patch,
            });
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
            patches: pkg_patch_previews,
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

    let (receipt_sha256, canonical_receipt_bytes) = compute_profile_receipt_with_extension(
        &ReceiptInput {
            schema: &manifest.schema,
            id: manifest.id.as_str(),
            source_sha256,
            source_len: source_len as u64,
            derived_sha256,
            derived_len: derived_image.bytes.len() as u64,
            sim_policy_sha256,
            packages: &receipt_packages,
        },
        extension_digest,
    );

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
    if all_permissions.contains(&Permission::EffectWrite) {
        effect_classes.push("wasm-extension(write)");
    } else if resolved_extension.is_some() {
        effect_classes.push("wasm-extension(observe)");
    }

    let already_approved =
        check_receipt_approved(outer_paths, receipt_sha256, &canonical_receipt_bytes)?;

    let extension_preview = resolved_extension.as_ref().map(|e| e.preview.clone());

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
        extension: extension_preview,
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
        extension: resolved_extension,
        extension_digest,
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

struct ProfileAssets {
    title_settings_overrides: BTreeMap<String, SettingValue>,
    active_title_simulation_digest: [u8; 32],
    memory_rules: Option<MemoryRuleGroup>,
    active_write_once_sequences: BTreeSet<u64>,
    expected_m1_rules_digest: Option<[u8; 32]>,
    rule_sequence_map: Vec<RuleSequenceMapping>,
    pkg_receipt_settings: Vec<Vec<ReceiptSettingRecord>>,
    resolved_pack: Option<ResolvedTexturePack>,
    resolved_extension: Option<ResolvedExtension>,
}

/// Both runtime save-chip variants expose the same setting types and scopes.
/// Bundle checks need neither the chip-dependent defaults nor a launch receipt.
#[cfg(fn64_runtime_rom)]
pub(crate) fn validate_bundle_assets(
    manifest: &ModProfileManifest,
    dir: &PinnedDirHandle,
) -> Result<(), ModProfileError> {
    resolve_assets(
        manifest,
        dir,
        runtime_derived_setting_decls(CartridgeSaveChip::None),
        DerivedRomDigest::from_bytes(manifest.output_sha256),
        &[],
    )?;
    Ok(())
}

fn resolve_assets(
    manifest: &ModProfileManifest,
    manifest_dir_handle: &PinnedDirHandle,
    setting_decls: &'static [SettingDecl],
    derived_sha256: DerivedRomDigest,
    confirmed_data_ranges: &[HostConfirmedDataRange],
) -> Result<ProfileAssets, ModProfileError> {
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
            let decl = setting_decls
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
        simulation_settings_digest(setting_decls, &setting_store);

    // Step 6: Resolve and merge memory rules into ONE `MemoryRuleGroup`.
    // Mutating rules receive dense global sequence numbers `1..` while
    // read-only `Watch` rules receive disjoint global sequence numbers starting
    // at `WATCH_RULE_SEQUENCE_BASE`, so adding/removing/reordering watch-only
    // rules never shifts any mutator's sequence number or alters M1's digest / `S`.
    let mut merged_rules: Vec<MemoryRule> = Vec::new();
    let mut rule_sequence_map: Vec<RuleSequenceMapping> = Vec::new();
    let mut next_mutator_seq: u64 = 1;
    let mut next_watch_seq: u64 = WATCH_RULE_SEQUENCE_BASE;

    for (pkg_idx, pkg) in manifest.packages.iter().enumerate() {
        for (file_idx, rule_decl) in pkg.memory_rules.iter().enumerate() {
            pkg_required_perms[pkg_idx].insert(Permission::MemoryRead);
            let bytes = read_confined_rel_file_once_from(
                manifest_dir_handle,
                &rule_decl.path,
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
                let is_watch = matches!(rule.action, MemoryRuleAction::Watch);
                if !is_watch {
                    // Any mutator (even when disabled) requires `memory.write`.
                    pkg_required_perms[pkg_idx].insert(Permission::MemoryWrite);
                }
                let orig_id = rule.rule_id.clone();
                let orig_seq = rule.sequence_number;
                let final_id = format!("{}/{file_idx}/{orig_id}", pkg.id.as_str());
                let final_seq = if is_watch {
                    let s = next_watch_seq;
                    next_watch_seq += 1;
                    s
                } else {
                    let s = next_mutator_seq;
                    next_mutator_seq += 1;
                    s
                };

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
            manifest_dir_handle,
            pkg.id.as_str(),
            &pack_decl.path,
            pack_decl.tree_sha256,
            derived_sha256,
        )?;
        resolved_pack = Some(pack);
    }

    // Step 7b: Resolve optional v2 WASM extension (feature-gated, admitted,
    // compiled eagerly without instantiation, range-verified).
    let resolved_extension =
        if let Some((ext_pkg_idx, ext_pkg, ext_decl)) = find_manifest_extension(manifest) {
            pkg_required_perms[ext_pkg_idx].extend(ext_decl.required_permissions());
            let m1_slice = memory_rules
                .as_ref()
                .map(MemoryRuleGroup::rules)
                .unwrap_or(&[]);
            Some(resolve_extension(
                manifest_dir_handle,
                ext_pkg,
                ext_decl,
                derived_sha256,
                m1_slice,
                confirmed_data_ranges,
            )?)
        } else {
            None
        };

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

    Ok(ProfileAssets {
        title_settings_overrides,
        active_title_simulation_digest,
        memory_rules,
        active_write_once_sequences,
        expected_m1_rules_digest,
        rule_sequence_map,
        pkg_receipt_settings,
        resolved_pack,
        resolved_extension,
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
    manifest_dir_handle: &PinnedDirHandle,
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

    // Walk and pin the pack directory strictly from the single pinned manifest
    // directory handle, and enumerate at most MAX_PACK_FILES entries during walk.
    let pack_handle = open_confined_rel_dir_from(manifest_dir_handle, rel)?;
    let entry_names = pack_handle
        .list_entries_bounded(rel.as_str(), MAX_PACK_FILES)
        .map_err(|e| err(e.to_string()))?;

    let mut seen_hashes: BTreeMap<TextureHash, String> = BTreeMap::new();
    let mut entries = Vec::with_capacity(entry_names.len());
    let mut tree_entries = Vec::with_capacity(entry_names.len());
    let mut cumulative_encoded: u64 = 0;
    let mut cumulative_decoded: u64 = 0;

    for file_name in entry_names {
        let label = format!("{}/{file_name}", rel.as_str());
        // Open directly via pinned `openat(..., O_NOFOLLOW)` so symlinks and
        // non-regular files fail closed without reopening a pathname.
        let file = pack_handle
            .open_regular_file_component(&file_name, &label)
            .map_err(|e| err(e.to_string()))?
            .ok_or_else(|| err(format!("entry `{file_name}` disappeared during scan")))?;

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

        let meta = file
            .metadata()
            .map_err(|e| err(format!("cannot stat `{file_name}`: {e}")))?;
        let file_len = meta.len();
        if file_len == 0 || file_len > MAX_OVERRIDE_FILE_BYTES {
            return Err(err(format!(
                "file `{file_name}` size {file_len} outside 1..={MAX_OVERRIDE_FILE_BYTES}"
            )));
        }
        let remaining_encoded = MAX_PACK_ENCODED_BYTES.saturating_sub(cumulative_encoded);
        if file_len > remaining_encoded {
            return Err(err(format!(
                "cumulative encoded pack size exceeds {MAX_PACK_ENCODED_BYTES} bytes"
            )));
        }

        let max_read = remaining_encoded.min(MAX_OVERRIDE_FILE_BYTES) as usize;
        let bytes = read_file_bounded(file, &label, max_read).map_err(|e| err(e.to_string()))?;
        if bytes.len() as u64 != file_len {
            return Err(err(format!("file `{file_name}` changed size during read")));
        }
        cumulative_encoded = cumulative_encoded.saturating_add(bytes.len() as u64);
        let file_sha256: [u8; 32] = Sha256::digest(&bytes).into();

        // Preflight PNG/KTX2 headers against the remaining 512 MiB decoded
        // pixel budget BEFORE running full image decompression.
        let preflight_decoded = match format {
            TextureOverrideFormat::Png => preflight_png_decoded_bytes(&bytes)
                .map_err(|detail| err(format!("invalid PNG `{file_name}`: {detail}")))?,
            TextureOverrideFormat::Ktx2 => preflight_ktx2_decoded_bytes(&bytes)
                .map_err(|detail| err(format!("invalid KTX2 `{file_name}`: {detail}")))?,
            TextureOverrideFormat::Dds => {
                return Err(err(format!(
                    "DDS `{file_name}` is not supported in mod-profile texture packs"
                )))
            }
        };
        if cumulative_decoded.saturating_add(preflight_decoded) > MAX_PACK_DECODED_BYTES {
            return Err(err(format!(
                "cumulative decoded pack pixel bytes exceed {MAX_PACK_DECODED_BYTES} bytes"
            )));
        }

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
            TextureOverrideFormat::Dds => {
                return Err(err(format!(
                    "DDS `{file_name}` is not supported in mod-profile texture packs"
                )))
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

fn preflight_png_decoded_bytes(bytes: &[u8]) -> Result<u64, String> {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 33 || bytes[..8] != PNG_SIG {
        return Err("missing or truncated PNG header".into());
    }
    let ihdr_len = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
    if ihdr_len != 13 || &bytes[12..16] != b"IHDR" {
        return Err("first PNG chunk is not a 13-byte IHDR".into());
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    if width == 0 || height == 0 {
        return Err(format!("invalid zero PNG dimensions {width}x{height}"));
    }
    if width > MAX_OVERRIDE_TEXTURE_DIM || height > MAX_OVERRIDE_TEXTURE_DIM {
        return Err(format!(
            "PNG dimensions {width}x{height} exceed limit {MAX_OVERRIDE_TEXTURE_DIM}"
        ));
    }
    let (_, total_bytes) = full_mip_chain_rgba8_bytes(width, height);
    Ok(total_bytes)
}

fn preflight_ktx2_decoded_bytes(bytes: &[u8]) -> Result<u64, String> {
    const KTX2_SIG: [u8; 12] = [
        0xAB, 0x4B, 0x54, 0x58, 0x20, 0x32, 0x30, 0xBB, 0x0D, 0x0A, 0x1A, 0x0A,
    ];
    if bytes.len() < 80 || bytes[..12] != KTX2_SIG {
        return Err("missing or truncated KTX2 header".into());
    }
    let width = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
    let height = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
    let raw_levels = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
    if width == 0 || height == 0 {
        return Err(format!("invalid zero KTX2 dimensions {width}x{height}"));
    }
    if width > MAX_OVERRIDE_TEXTURE_DIM || height > MAX_OVERRIDE_TEXTURE_DIM {
        return Err(format!(
            "KTX2 dimensions {width}x{height} exceed limit {MAX_OVERRIDE_TEXTURE_DIM}"
        ));
    }
    let level_count = raw_levels.max(1);
    let max_possible_levels = 32 - width.max(height).leading_zeros();
    if level_count > max_possible_levels {
        return Err(format!(
            "KTX2 level_count {level_count} exceeds mip chain bound {max_possible_levels}"
        ));
    }
    let mut w = u64::from(width);
    let mut h = u64::from(height);
    let mut total = 0u64;
    for _ in 0..level_count {
        total = total.saturating_add(w.saturating_mul(h).saturating_mul(4));
        w = (w / 2).max(1);
        h = (h / 2).max(1);
    }
    Ok(total)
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
    #[cfg(not(unix))]
    {
        return Err(ModProfileError::CorruptStoredArtifact {
            path: dir.to_path_buf(),
            detail: "cannot enforce owner-only approval directory permissions on this platform"
                .into(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        fs::create_dir_all(dir).map_err(|source| ModProfileError::StorageIo {
            path: dir.to_path_buf(),
            source,
        })?;
        // Open the pinned directory handle FIRST (`O_DIRECTORY | O_NOFOLLOW`),
        // verify ownership via `fstat`, apply `fchmod(fd, 0o700)` on that exact
        // handle, and re-verify owner-only `fstat` metadata — never chmodding by path.
        let label = dir.display().to_string();
        let handle = PinnedDirHandle::open_root(dir, &label).map_err(|e| {
            ModProfileError::CorruptStoredArtifact {
                path: dir.to_path_buf(),
                detail: e.to_string(),
            }
        })?;
        let pre_meta = handle
            .metadata(&label)
            .map_err(|e| ModProfileError::CorruptStoredArtifact {
                path: dir.to_path_buf(),
                detail: e.to_string(),
            })?;
        let euid = unsafe { libc::geteuid() };
        if pre_meta.uid() != euid {
            return Err(ModProfileError::CorruptStoredArtifact {
                path: dir.to_path_buf(),
                detail: "approval directory is not owned by the current user".into(),
            });
        }
        handle
            .fchmod_owner_only(&label)
            .map_err(|e| ModProfileError::CorruptStoredArtifact {
                path: dir.to_path_buf(),
                detail: e.to_string(),
            })?;
        let post_meta = handle
            .metadata(&label)
            .map_err(|e| ModProfileError::CorruptStoredArtifact {
                path: dir.to_path_buf(),
                detail: e.to_string(),
            })?;
        verify_owner_only_metadata(&post_meta, dir, "approval directory")?;
        Ok(())
    }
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

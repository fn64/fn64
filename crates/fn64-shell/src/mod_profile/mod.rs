//! Tier 3 M2/M4: Mod profiles (`fn64.mod-profile.v1` and `fn64.mod-profile.v2`),
//! canonical receipts (`B`, `D`, `E`, `R`, `S`), isolated child profiles,
//! capability-scoped WASM extensions, and offline-only activation.

pub mod extension;
pub mod manifest;
pub mod preview;
pub mod receipt;
pub mod resolve;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use extension::{
    compute_extension_digest, ExtensionCellDecl, ExtensionDecl, ExtensionDigest,
    ExtensionEffectDecl, ExtensionEventDecl, ModProfileExtensionPreview, ResolvedExtension,
    EXTENSION_ABI_V1, EXTENSION_POLICY_VERSION, EXTENSION_RUNTIME_VERSION, MOD_PROFILE_SCHEMA_V2,
};
#[cfg(feature = "wasm-extensions")]
#[allow(unused_imports)]
pub use extension::WasmiExtensionAdapter;
#[allow(unused_imports)]
pub use manifest::{
    load_manifest_file, parse_manifest_bytes, parse_sha256_hex, ManifestError, ModProfileManifest,
    Permission, ProfileId, ProfileSettingValue, RelPath, SemVerTriple, MOD_PROFILE_SCHEMA_V1,
};
#[allow(unused_imports)]
pub use preview::{ModProfilePackagePreview, ModProfilePatchPreview, ModProfilePreview};
#[allow(unused_imports)]
pub use receipt::{
    compute_pack_tree_digest, compute_profile_receipt, compute_profile_receipt_with_extension,
    compute_sim_policy_digest, compute_sim_policy_digest_with_extension, encode_hex_32,
    recompute_receipt_digest, save_chip_token, setting_scope_token, tv_type_token,
    CanonicalPatchTuple, DerivedRomDigest, PackTreeDigest, PackTreeEntry, ProfileReceiptDigest,
    ProfileSimPolicyDigest, SourceRomDigest,
};
#[cfg(fn64_runtime_rom)]
#[allow(unused_imports)]
pub use resolve::resolve_mod_profile;
#[allow(unused_imports)]
pub use resolve::{
    approval_file_path, check_receipt_approved, child_profile_root,
    materialize_approved_child_profile, mod_profile_controller_pak_default, outer_data_root,
    record_receipt_approval, resolve_mod_profile_with, resolve_mod_profile_with_ranges,
    DiscoveredDerivedRom, ModProfileError, ResolvedModProfile, ResolvedTextureEntry,
    ResolvedTexturePack, RuleSequenceMapping,
};
